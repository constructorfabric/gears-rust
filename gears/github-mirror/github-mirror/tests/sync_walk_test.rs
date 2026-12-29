#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Arc;

use github_mirror::domain::ports::github::{ForceMode, GithubPort};
use github_mirror::domain::repo::{ListingFilter, PageWindow, RepoRunStatus};
use github_mirror::domain::scope::{CollectionMode, CollectionScope, ScopeConfig, SyncScope};
use github_mirror::infra::github::client::GithubClient;
use httpmock::MockServer;
use serde_json::json;
use toolkit_odata::ODataQuery;
use toolkit_security::SecurityContext;
use uuid::Uuid;

const OWNER: &str = "rust-lang";
const NAME: &str = "rust";
const SINCE: &str = "2026-08-20T00:00:00Z";

fn scope_of(objects: SyncScope) -> ScopeConfig {
    scope_with_actions(objects, CollectionMode::None)
}

fn scope_with_actions(objects: SyncScope, actions: CollectionMode) -> ScopeConfig {
    ScopeConfig {
        objects,
        collection: CollectionScope {
            actions,
            reactions: CollectionMode::None,
            timeline: CollectionMode::None,
            ..CollectionScope::default()
        },
    }
}

async fn mock_repository(server: &MockServer) {
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust");
            then.status(200).json_body(json!({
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
            }));
        })
        .await;
}

async fn sync_with_since(
    server: &MockServer,
    ctx: &SecurityContext,
    objects: SyncScope,
) -> Arc<common::ConcreteService> {
    let github: Arc<dyn GithubPort> =
        Arc::new(GithubClient::new(server.base_url(), None).expect("client must build"));
    let service = common::service_with_github(common::inmem_db().await, &server.base_url(), github);
    let mut pump = common::SyncPump::take(&service).await;
    service
        .enqueue_sync(
            ctx,
            OWNER,
            NAME,
            Some(scope_of(objects)),
            ForceMode::None,
            Some(common::instant(SINCE)),
        )
        .await
        .expect("the sync must queue");
    assert_eq!(pump.drain(&service).await, 1);
    service
}

fn pull(id: i64, number: i64, state: &str, updated_at: &str) -> serde_json::Value {
    json!({
        "id": id, "number": number, "title": "a pr", "state": state,
        "user": { "id": 75, "login": "erin", "type": "User" },
        "draft": false, "merged_at": null,
        "head": { "sha": "h1", "ref": "feature" },
        "base": { "sha": "b1", "ref": "master" },
        "html_url": format!("https://github.com/rust-lang/rust/pull/{number}"),
        "created_at": "2026-08-01T00:00:00Z",
        "updated_at": updated_at, "closed_at": null
    })
}

#[tokio::test]
async fn since_stops_the_pull_walk_and_open_pulls_are_walked_on_their_own() {
    let server = MockServer::start_async().await;
    mock_repository(&server).await;
    let all_page = |page: &'static str, next: Option<u32>, body: serde_json::Value| {
        let next = next.map(|n| {
            format!(
                "<{}/repos/rust-lang/rust/pulls?state=all&page={n}>; rel=\"next\"",
                server.base_url()
            )
        });
        server.mock_async(move |when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/pulls")
                .query_param("state", "all")
                .query_param("page", page);
            let then = then.status(200);
            let then = match next {
                Some(next) => then.header("link", next),
                None => then,
            };
            then.json_body(body);
        })
    };
    let open_page = |page: &'static str, body: serde_json::Value| {
        server.mock_async(move |when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/pulls")
                .query_param("state", "open")
                .query_param("page", page);
            then.status(200).json_body(body);
        })
    };

    let all_one = all_page(
        "1",
        Some(2),
        json!([
            pull(1, 101, "closed", "2026-08-25T00:00:00Z"),
            pull(2, 102, "closed", "2026-08-21T00:00:00Z"),
        ]),
    )
    .await;
    let all_two = all_page(
        "2",
        Some(3),
        json!([
            pull(3, 103, "open", "2026-08-15T00:00:00Z"),
            pull(4, 104, "closed", "2026-08-12T00:00:00Z"),
        ]),
    )
    .await;
    let all_three = all_page(
        "3",
        Some(4),
        json!([pull(5, 105, "open", "2026-08-05T00:00:00Z")]),
    )
    .await;
    let all_four = all_page("4", None, json!([])).await;
    let open_one = open_page(
        "1",
        json!([
            pull(3, 103, "open", "2026-08-15T00:00:00Z"),
            pull(5, 105, "open", "2026-08-05T00:00:00Z"),
            pull(6, 106, "open", "2026-07-01T00:00:00Z"),
        ]),
    )
    .await;
    let open_two = open_page("2", json!([])).await;
    let comments = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/pulls/comments")
                .query_param_missing("since");
            then.status(200).json_body(json!([]));
        })
        .await;

    let ctx = common::caller_in(Uuid::new_v4());
    let service = sync_with_since(
        &server,
        &ctx,
        SyncScope {
            pull_requests: true,
            ..SyncScope::none()
        },
    )
    .await;

    let mut stored: Vec<i64> = service
        .list_pull_requests(
            &ctx,
            OWNER,
            NAME,
            PageWindow::first(50),
            ListingFilter::default(),
        )
        .await
        .expect("pull requests must list")
        .0
        .items
        .iter()
        .map(|pull| pull.number)
        .collect();
    stored.sort_unstable();
    assert_eq!(
        stored,
        [101, 102, 103, 105, 106],
        "104 is closed and older than `since`, so it is dropped; 105 and 106 are \
         open, so the open walk brings them although they are older than `since`"
    );

    all_one.assert_calls_async(1).await;
    all_two.assert_calls_async(1).await;
    all_three.assert_calls_async(0).await;
    all_four.assert_calls_async(0).await;
    open_one.assert_calls_async(1).await;
    open_two.assert_calls_async(0).await;
    comments.assert_calls_async(1).await;
}

#[tokio::test]
async fn the_issue_events_walk_stops_at_the_first_page_older_than_since() {
    let server = MockServer::start_async().await;
    mock_repository(&server).await;
    let event = |id: i64, created_at: &str| {
        json!({
            "id": id, "event": "labeled",
            "actor": { "login": "grace" }, "label": { "name": "bug" },
            "commit_id": null, "created_at": created_at, "issue": { "number": 11 }
        })
    };
    let events_page = |page: &'static str, next: Option<u32>, body: serde_json::Value| {
        let next = next.map(|n| {
            format!(
                "<{}/repos/rust-lang/rust/issues/events?page={n}>; rel=\"next\"",
                server.base_url()
            )
        });
        server.mock_async(move |when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/issues/events")
                .query_param("page", page);
            let then = then.status(200);
            let then = match next {
                Some(next) => then.header("link", next),
                None => then,
            };
            then.json_body(body);
        })
    };

    let issues = server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/issues");
            then.status(200).json_body(json!([]));
        })
        .await;
    let comments = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/issues/comments")
                .query_param_missing("since");
            then.status(200).json_body(json!([]));
        })
        .await;
    let first_page = events_page(
        "1",
        Some(2),
        json!([
            event(1, "2026-08-25T00:00:00Z"),
            event(2, "2026-08-18T00:00:00Z"),
        ]),
    )
    .await;
    let second_page = events_page(
        "2",
        Some(3),
        json!([
            event(3, "2026-08-15T00:00:00Z"),
            event(4, "2026-08-12T00:00:00Z"),
        ]),
    )
    .await;
    let third_page = events_page("3", Some(4), json!([event(5, "2026-08-05T00:00:00Z")])).await;
    let fourth_page = events_page("4", None, json!([])).await;

    sync_with_since(
        &server,
        &common::caller(),
        SyncScope {
            issues: true,
            ..SyncScope::none()
        },
    )
    .await;

    issues.assert_calls_async(2).await;
    comments.assert_calls_async(1).await;
    first_page.assert_calls_async(1).await;
    second_page.assert_calls_async(1).await;
    third_page.assert_calls_async(0).await;
    fourth_page.assert_calls_async(0).await;
}

/// One mirror that runs several syncs of `rust-lang/rust` in a row, so a
/// later sync sees what an earlier one stored. `configured` is the gear's
/// configured scope: a sync on it moves the watermarks.
struct Mirror {
    service: Arc<common::ConcreteService>,
    pump: common::SyncPump,
    ctx: SecurityContext,
}

impl Mirror {
    async fn over(server: &MockServer, configured: ScopeConfig) -> Self {
        let github: Arc<dyn GithubPort> =
            Arc::new(GithubClient::new(server.base_url(), None).expect("client must build"));
        let service = Arc::new(common::build_service_scoped(
            common::inmem_db().await,
            &server.base_url(),
            github,
            common::enforcer(),
            std::time::Duration::from_mins(5),
            configured,
        ));
        let pump = common::SyncPump::take(&service).await;
        Self {
            service,
            pump,
            ctx: common::caller_in(Uuid::new_v4()),
        }
    }

    async fn sync(&mut self, scope: ScopeConfig) {
        self.sync_since(scope, None).await;
    }

    async fn sync_since(&mut self, scope: ScopeConfig, since: Option<&str>) {
        self.service
            .enqueue_sync(
                &self.ctx,
                OWNER,
                NAME,
                Some(scope),
                ForceMode::None,
                since.map(common::instant),
            )
            .await
            .expect("the sync must queue");
        assert_eq!(self.pump.drain(&self.service).await, 1);
    }

    async fn assert_last_sync_completed(&self) {
        let statuses = self
            .service
            .list_repo_sync_status(&self.ctx, &ODataQuery::default(), None)
            .await
            .expect("the run status must list")
            .items;
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].status, RepoRunStatus::Complete);
    }
}

async fn mock_empty_list(server: &MockServer, path: &'static str) {
    server
        .mock_async(move |when, then| {
            when.method("GET").path(path);
            then.status(200).json_body(json!([]));
        })
        .await;
}

/// Page one of `path` with `etag` and a `next` link to page two. The issues
/// walk asks page one without a `page` parameter, the others with `page=1`.
async fn mock_page_one<'a>(
    server: &'a MockServer,
    path: &'static str,
    numbered: bool,
    etag: &'static str,
    body: serde_json::Value,
) -> httpmock::Mock<'a> {
    let next = format!("<{}{path}?page=2>; rel=\"next\"", server.base_url());
    server
        .mock_async(move |when, then| {
            let when = when.method("GET").path(path);
            if numbered {
                when.query_param("page", "1");
            } else {
                when.query_param_missing("page");
            }
            then.status(200)
                .header("etag", etag)
                .header("link", next)
                .json_body(body);
        })
        .await
}

async fn mock_later_page<'a>(
    server: &'a MockServer,
    path: &'static str,
    page: &'static str,
) -> httpmock::Mock<'a> {
    server
        .mock_async(move |when, then| {
            when.method("GET").path(path).query_param("page", page);
            then.status(200).json_body(json!([]));
        })
        .await
}

/// Three syncs of one family: the first walks page two; the second gets the
/// stored `ETag` back on page one and must not ask for page two; the third
/// gets a new `ETag` and must walk page two again.
async fn assert_unchanged_page_one_skips_the_rest(
    path: &'static str,
    numbered: bool,
    objects: SyncScope,
    body: &serde_json::Value,
    other_lists: &[&'static str],
) {
    let server = MockServer::start_async().await;
    mock_repository(&server).await;
    for list in other_lists {
        mock_empty_list(&server, list).await;
    }
    let page_two = mock_later_page(&server, path, "2").await;
    mock_later_page(&server, path, "3").await;
    let first = mock_page_one(&server, path, numbered, "\"v1\"", body.clone()).await;
    let mut mirror = Mirror::over(&server, scope_of(objects)).await;

    mirror.sync(scope_of(objects)).await;
    page_two.assert_calls_async(1).await;

    mirror.sync(scope_of(objects)).await;
    page_two.assert_calls_async(1).await;

    first.delete_async().await;
    mock_page_one(&server, path, numbered, "\"v2\"", body.clone()).await;
    mirror.sync(scope_of(objects)).await;
    page_two.assert_calls_async(2).await;
}

#[tokio::test]
async fn an_unchanged_first_issues_page_skips_the_rest_of_the_walk() {
    let issue = json!([{
        "id": 1, "number": 11, "title": "an issue", "state": "closed",
        "user": { "id": 71, "login": "alice", "type": "User" },
        "created_at": "2026-08-01T00:00:00Z", "updated_at": "2026-08-20T00:00:00Z",
        "closed_at": "2026-08-20T00:00:00Z",
        "html_url": "https://github.com/rust-lang/rust/issues/11"
    }]);
    assert_unchanged_page_one_skips_the_rest(
        "/repos/rust-lang/rust/issues",
        false,
        SyncScope {
            issues: true,
            ..SyncScope::none()
        },
        &issue,
        &[
            "/repos/rust-lang/rust/issues/comments",
            "/repos/rust-lang/rust/issues/events",
        ],
    )
    .await;
}

#[tokio::test]
async fn an_unchanged_first_pulls_page_skips_the_rest_of_the_walk() {
    assert_unchanged_page_one_skips_the_rest(
        "/repos/rust-lang/rust/pulls",
        true,
        SyncScope {
            pull_requests: true,
            ..SyncScope::none()
        },
        &json!([pull(1, 101, "closed", "2026-08-25T00:00:00Z")]),
        &["/repos/rust-lang/rust/pulls/comments"],
    )
    .await;
}

#[tokio::test]
async fn an_unchanged_first_commits_page_skips_the_rest_of_the_walk() {
    let commit = json!([{
        "sha": "c1",
        "commit": {
            "message": "first",
            "author": { "date": "2026-08-19T00:00:00Z" },
            "committer": { "date": "2026-08-19T00:00:00Z" }
        },
        "author": { "id": 71, "login": "alice", "type": "User" },
        "committer": { "id": 72, "login": "bob", "type": "User" }
    }]);
    assert_unchanged_page_one_skips_the_rest(
        "/repos/rust-lang/rust/commits",
        true,
        SyncScope {
            commits: true,
            ..SyncScope::none()
        },
        &commit,
        &["/repos/rust-lang/rust/comments"],
    )
    .await;
}

fn workflow_run(id: i64, head_sha: &str) -> serde_json::Value {
    json!({
        "id": id, "workflow_id": 8, "run_number": id, "run_attempt": 1,
        "name": "CI", "event": "pull_request", "status": "completed",
        "conclusion": "success", "head_branch": "feature", "head_sha": head_sha,
        "actor": { "login": "alice" },
        "created_at": "2026-08-20T00:00:00Z", "updated_at": "2026-08-20T00:00:00Z",
        "html_url": format!("https://github.com/rust-lang/rust/actions/runs/{id}")
    })
}

#[tokio::test]
async fn in_open_mode_only_runs_of_open_pull_heads_get_their_jobs() {
    let server = MockServer::start_async().await;
    mock_repository(&server).await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/pulls")
                .query_param("state", "all");
            then.status(200)
                .json_body(json!([pull(1, 101, "open", "2026-08-25T00:00:00Z")]));
        })
        .await;
    mock_empty_list(&server, "/repos/rust-lang/rust/pulls/comments").await;
    for (path, body) in [
        (
            "/repos/rust-lang/rust/actions/workflows",
            json!({ "total_count": 0, "workflows": [] }),
        ),
        (
            "/repos/rust-lang/rust/actions/runs",
            json!({ "total_count": 2, "workflow_runs": [workflow_run(81, "h1"), workflow_run(82, "c1")] }),
        ),
        ("/repos/rust-lang/rust/deployments", json!([])),
        (
            "/repos/rust-lang/rust/actions/artifacts",
            json!({ "total_count": 0, "artifacts": [] }),
        ),
    ] {
        server
            .mock_async(move |when, then| {
                when.method("GET").path(path);
                then.status(200).json_body(body);
            })
            .await;
    }
    let jobs_of = |run: &'static str| {
        server.mock_async(move |when, then| {
            when.method("GET")
                .path(format!("/repos/rust-lang/rust/actions/runs/{run}/jobs"));
            then.status(200)
                .json_body(json!({ "total_count": 0, "jobs": [] }));
        })
    };
    let open_head_jobs = jobs_of("81").await;
    let other_jobs = jobs_of("82").await;
    let mut mirror = Mirror::over(&server, ScopeConfig::default()).await;

    mirror
        .sync(scope_with_actions(
            SyncScope {
                pull_requests: true,
                ..SyncScope::none()
            },
            CollectionMode::Open,
        ))
        .await;
    mirror
        .sync(scope_with_actions(
            SyncScope {
                github_actions: true,
                ..SyncScope::none()
            },
            CollectionMode::Open,
        ))
        .await;

    open_head_jobs.assert_calls_async(1).await;
    other_jobs.assert_calls_async(0).await;
}

fn gh_commit(sha: &str, date: &str) -> serde_json::Value {
    json!({
        "sha": sha,
        "commit": {
            "message": format!("commit {sha}"),
            "author": { "date": date },
            "committer": { "date": date }
        },
        "author": { "id": 71, "login": "alice", "type": "User" },
        "committer": { "id": 72, "login": "bob", "type": "User" }
    })
}

#[tokio::test]
async fn a_repeat_sync_reads_only_the_commits_pushed_since_the_head_it_saw() {
    let server = MockServer::start_async().await;
    mock_repository(&server).await;
    mock_empty_list(&server, "/repos/rust-lang/rust/comments").await;
    let page_two = mock_later_page(&server, "/repos/rust-lang/rust/commits", "2").await;
    let first = mock_page_one(
        &server,
        "/repos/rust-lang/rust/commits",
        true,
        "\"v1\"",
        json!([gh_commit("c1", "2026-08-19T00:00:00Z")]),
    )
    .await;
    let compare = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/compare/c1...c2");
            then.status(200).json_body(json!({
                "status": "ahead",
                "total_commits": 1,
                "commits": [gh_commit("c2", "2026-08-21T00:00:00Z")]
            }));
        })
        .await;
    let commits = SyncScope {
        commits: true,
        ..SyncScope::none()
    };
    let mut mirror = Mirror::over(&server, scope_of(commits)).await;

    mirror.sync(scope_of(commits)).await;
    page_two.assert_calls_async(1).await;
    compare.assert_calls_async(0).await;

    first.delete_async().await;
    mock_page_one(
        &server,
        "/repos/rust-lang/rust/commits",
        true,
        "\"v2\"",
        json!([
            gh_commit("c2", "2026-08-21T00:00:00Z"),
            gh_commit("c1", "2026-08-19T00:00:00Z")
        ]),
    )
    .await;
    mirror.sync(scope_of(commits)).await;

    compare.assert_calls_async(1).await;
    page_two.assert_calls_async(1).await;
}

const LISTED_AT: &str = "2026-08-25T10:00:00Z";
const CHANGED_AT: &str = "2026-08-25T10:05:00Z";

fn batched_pull(number: i64, updated_at: &str) -> serde_json::Value {
    json!({
        "number": number,
        "updatedAt": updated_at,
        "additions": 40,
        "deletions": 7,
        "changedFiles": 1,
        "comments": { "totalCount": 3 },
        "reviews": {
            "pageInfo": { "hasNextPage": false },
            "nodes": [{
                "fullDatabaseId": (number * 10).to_string(),
                "author": {
                    "__typename": "Bot", "login": "reviewer", "databaseId": 76,
                    "avatarUrl": null, "url": null
                },
                "state": "APPROVED",
                "body": "from the batch",
                "commit": { "oid": "h1" },
                "submittedAt": "2026-08-24T00:00:00Z",
                "url": null
            }]
        },
        "commits": {
            "totalCount": 1,
            "pageInfo": { "hasNextPage": false },
            "nodes": [{
                "commit": {
                    "oid": format!("sha-{number}"),
                    "message": "from the batch",
                    "url": null,
                    "authoredDate": "2026-08-23T00:00:00Z",
                    "committedDate": "2026-08-23T00:00:00Z",
                    "author": {
                        "name": "Erin", "email": "erin@example.com",
                        "user": { "login": "erin" }
                    },
                    "committer": {
                        "name": "GitHub", "email": "noreply@github.com", "user": null
                    }
                }
            }]
        },
        "reviewThreads": {
            "pageInfo": { "hasNextPage": false },
            "nodes": [{
                "id": format!("thread-{number}"),
                "isResolved": true,
                "isOutdated": false,
                "path": "src/lib.rs",
                "line": 12,
                "resolvedBy": { "login": "erin" },
                "comments": { "totalCount": 2 }
            }]
        }
    })
}

fn asked_numbers(request: &httpmock::HttpMockRequest) -> Vec<i64> {
    let body: serde_json::Value =
        serde_json::from_str(&request.body_string()).expect("the request must be JSON");
    (0..)
        .map_while(|i| body["variables"][format!("n{i}")].as_i64())
        .collect()
}

fn asked_pull(request: &httpmock::HttpMockRequest) -> i64 {
    request
        .uri()
        .path()
        .split('/')
        .nth(5)
        .and_then(|number| number.parse().ok())
        .expect("the path must name a pull number")
}

fn json_response(body: &serde_json::Value) -> httpmock::HttpMockResponse {
    httpmock::HttpMockResponse::builder()
        .status(200)
        .header("content-type", "application/json")
        .body(body.to_string())
        .build()
}

fn whole_batch(numbers: &[i64]) -> serde_json::Value {
    batch_answer(
        numbers
            .iter()
            .map(|number| batched_pull(*number, LISTED_AT))
            .collect(),
    )
}

fn failed_batch() -> serde_json::Value {
    json!({
        "data": null,
        "errors": [{ "message": "Something went wrong while executing your query" }]
    })
}

fn batch_answer(pulls: Vec<serde_json::Value>) -> serde_json::Value {
    let repository: serde_json::Map<String, serde_json::Value> = pulls
        .into_iter()
        .enumerate()
        .map(|(i, pull)| (format!("p{i}"), pull))
        .collect();
    json!({ "data": { "rateLimit": { "cost": 1 }, "repository": repository } })
}

async fn mock_batch(
    server: &MockServer,
    answer: impl Fn(&[i64]) -> serde_json::Value + Send + Sync + 'static,
) -> httpmock::Mock<'_> {
    server
        .mock_async(move |when, then| {
            when.method("POST").path("/graphql").body_includes("$n0");
            then.respond_with(move |request| json_response(&answer(&asked_numbers(request))));
        })
        .await
}

struct RestReads<'a> {
    details: httpmock::Mock<'a>,
    reviews: httpmock::Mock<'a>,
    commits: httpmock::Mock<'a>,
    threads: httpmock::Mock<'a>,
}

impl<'a> RestReads<'a> {
    async fn mock(server: &'a MockServer, updated_at: &'static str) -> Self {
        let details = server
            .mock_async(|when, then| {
                when.method("GET")
                    .path_matches(r"^/repos/rust-lang/rust/pulls/\d+$");
                then.respond_with(move |request| {
                    let number = asked_pull(request);
                    let mut detail = pull(number, number, "closed", updated_at);
                    detail["additions"] = json!(70);
                    detail["deletions"] = json!(9);
                    json_response(&detail)
                });
            })
            .await;
        let reviews = server
            .mock_async(|when, then| {
                when.method("GET")
                    .path_matches(r"^/repos/rust-lang/rust/pulls/\d+/reviews$");
                then.respond_with(|request| {
                    let id = asked_pull(request) * 10;
                    json_response(&json!([
                        { "id": id + 1, "state": "COMMENTED", "body": "from REST" },
                        { "id": id + 2, "state": "APPROVED", "body": "from REST" }
                    ]))
                });
            })
            .await;
        let commits = server
            .mock_async(|when, then| {
                when.method("GET")
                    .path_matches(r"^/repos/rust-lang/rust/pulls/\d+/commits$");
                then.respond_with(|request| {
                    let number = asked_pull(request);
                    let commit = |sha: String| {
                        json!({
                            "sha": sha,
                            "commit": {
                                "message": "from REST",
                                "author": { "date": "2026-08-23T00:00:00Z" },
                                "committer": { "date": "2026-08-23T00:00:00Z" }
                            },
                            "author": null,
                            "committer": { "login": "web-flow" }
                        })
                    };
                    json_response(&json!([
                        commit(format!("sha-{number}")),
                        commit(format!("sha-{number}-second"))
                    ]))
                });
            })
            .await;
        let threads = server
            .mock_async(|when, then| {
                when.method("POST").path("/graphql").body_includes("$after");
                then.status(200).json_body(json!({
                    "data": { "repository": { "pullRequest": { "reviewThreads": {
                        "pageInfo": { "hasNextPage": false, "endCursor": null },
                        "nodes": []
                    } } } }
                }));
            })
            .await;
        Self {
            details,
            reviews,
            commits,
            threads,
        }
    }
}

async fn mock_listed_pulls(server: &MockServer, numbers: impl Iterator<Item = i64>) {
    mock_repository(server).await;
    let listed: Vec<serde_json::Value> = numbers
        .map(|number| pull(number, number, "closed", LISTED_AT))
        .collect();
    server
        .mock_async(move |when, then| {
            when.method("GET").path("/repos/rust-lang/rust/pulls");
            then.status(200).json_body(json!(listed));
        })
        .await;
    mock_empty_list(server, "/repos/rust-lang/rust/pulls/comments").await;
    mock_pull_files(server).await;
}

async fn mock_pull_files(server: &MockServer) {
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path_matches(r"^/repos/rust-lang/rust/pulls/\d+/files$");
            then.status(200).json_body(json!([{
                "filename": "src/lib.rs", "status": "modified",
                "additions": 1, "deletions": 1, "changes": 2, "sha": "blob1"
            }]));
        })
        .await;
}

async fn sync_pulls(server: &MockServer, force: ForceMode) -> Mirror {
    let pulls = SyncScope {
        pull_requests: true,
        ..SyncScope::none()
    };
    let mut mirror = Mirror::over(server, scope_of(pulls)).await;
    mirror
        .service
        .enqueue_sync(&mirror.ctx, OWNER, NAME, Some(scope_of(pulls)), force, None)
        .await
        .expect("the sync must queue");
    assert_eq!(mirror.pump.drain(&mirror.service).await, 1);
    mirror
}

impl Mirror {
    async fn pull(&self, number: i64) -> github_mirror_sdk::PullRequest {
        self.service
            .get_pull_request(&self.ctx, OWNER, NAME, number)
            .await
            .expect("the pull request must be stored")
    }

    async fn pull_numbers(&self) -> Vec<i64> {
        let mut numbers: Vec<i64> = self
            .service
            .list_pull_requests(
                &self.ctx,
                OWNER,
                NAME,
                PageWindow::first(50),
                ListingFilter::default(),
            )
            .await
            .expect("pull requests must list")
            .0
            .items
            .iter()
            .map(|pull| pull.number)
            .collect();
        numbers.sort_unstable();
        numbers
    }

    async fn reviews(&self, number: i64) -> Vec<github_mirror_sdk::Review> {
        self.service
            .list_reviews(&self.ctx, OWNER, NAME, number, PageWindow::first(50))
            .await
            .expect("reviews must list")
            .items
    }

    async fn commits(&self, number: i64) -> Vec<github_mirror_sdk::PullRequestCommit> {
        self.service
            .list_pull_request_commits(&self.ctx, OWNER, NAME, number, PageWindow::first(50))
            .await
            .expect("commits must list")
            .items
    }

    async fn commit_shas(&self, number: i64) -> Vec<String> {
        let mut shas: Vec<String> = self
            .commits(number)
            .await
            .into_iter()
            .map(|commit| commit.sha)
            .collect();
        shas.sort_unstable();
        shas
    }

    async fn threads(&self, number: i64) -> Vec<github_mirror_sdk::ReviewThread> {
        self.service
            .list_review_threads(&self.ctx, OWNER, NAME, number, &ODataQuery::default(), None)
            .await
            .expect("review threads must list")
            .items
    }
}

#[tokio::test]
async fn a_full_batch_stores_pull_details_without_reading_them_over_rest() {
    let server = MockServer::start_async().await;
    mock_listed_pulls(&server, 101..=102).await;
    let rest = RestReads::mock(&server, LISTED_AT).await;
    let batch = mock_batch(&server, whole_batch).await;

    let mirror = sync_pulls(&server, ForceMode::None).await;

    for number in [101, 102] {
        let pull = mirror.pull(number).await;
        assert_eq!((pull.lines_added, pull.lines_removed), (40, 7));

        let reviews = mirror.reviews(number).await;
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0].id, number * 10);
        assert_eq!(reviews[0].author_login.as_deref(), Some("reviewer[bot]"));
        assert_eq!(reviews[0].state, "APPROVED");
        assert_eq!(reviews[0].commit_id.as_deref(), Some("h1"));

        let commits = mirror.commits(number).await;
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].sha, format!("sha-{number}"));
        assert_eq!(commits[0].author_login.as_deref(), Some("erin"));
        assert_eq!(commits[0].committer_login.as_deref(), Some("web-flow"));

        let threads = mirror.threads(number).await;
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].id, format!("thread-{number}"));
        assert!(threads[0].is_resolved);
        assert_eq!(threads[0].resolved_by.as_deref(), Some("erin"));
        assert_eq!(threads[0].comments_count, 2);
    }
    batch.assert_calls_async(1).await;
    rest.details.assert_calls_async(0).await;
    rest.reviews.assert_calls_async(0).await;
    rest.commits.assert_calls_async(0).await;
    rest.threads.assert_calls_async(0).await;
}

#[tokio::test]
async fn a_pull_changed_after_the_listing_is_read_over_rest() {
    let server = MockServer::start_async().await;
    mock_listed_pulls(&server, 101..=102).await;
    let rest = RestReads::mock(&server, CHANGED_AT).await;
    let batch = mock_batch(&server, |numbers| {
        batch_answer(
            numbers
                .iter()
                .map(|number| {
                    let updated_at = if *number == 101 {
                        CHANGED_AT
                    } else {
                        LISTED_AT
                    };
                    batched_pull(*number, updated_at)
                })
                .collect(),
        )
    })
    .await;

    let mirror = sync_pulls(&server, ForceMode::None).await;

    let changed = mirror.pull(101).await;
    assert_eq!((changed.lines_added, changed.lines_removed), (70, 9));
    assert_eq!(mirror.reviews(101).await.len(), 2);
    let unchanged = mirror.pull(102).await;
    assert_eq!((unchanged.lines_added, unchanged.lines_removed), (40, 7));
    assert_eq!(mirror.reviews(102).await.len(), 1);
    batch.assert_calls_async(1).await;
    rest.details.assert_calls_async(1).await;
    rest.reviews.assert_calls_async(1).await;
    rest.commits.assert_calls_async(1).await;
    rest.threads.assert_calls_async(1).await;
}

#[tokio::test]
async fn only_the_part_that_does_not_fit_the_batch_is_read_over_rest() {
    let server = MockServer::start_async().await;
    mock_listed_pulls(&server, 101..=101).await;
    let rest = RestReads::mock(&server, LISTED_AT).await;
    let batch = mock_batch(&server, |_| {
        let mut pull = batched_pull(101, LISTED_AT);
        pull["reviews"]["pageInfo"]["hasNextPage"] = json!(true);
        batch_answer(vec![pull])
    })
    .await;

    let mirror = sync_pulls(&server, ForceMode::None).await;

    let mut reviews: Vec<i64> = mirror.reviews(101).await.iter().map(|r| r.id).collect();
    reviews.sort_unstable();
    assert_eq!(reviews, [1011, 1012], "the reviews must come from REST");
    assert_eq!(mirror.commits(101).await[0].sha, "sha-101");
    assert_eq!(mirror.threads(101).await[0].id, "thread-101");
    batch.assert_calls_async(1).await;
    rest.reviews.assert_calls_async(1).await;
    rest.details.assert_calls_async(0).await;
    rest.commits.assert_calls_async(0).await;
    rest.threads.assert_calls_async(0).await;
}

#[tokio::test]
async fn a_failed_batch_reads_its_pull_over_rest_and_halves_the_next_batch() {
    let server = MockServer::start_async().await;
    mock_listed_pulls(&server, 101..=125).await;
    let sizes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let asked = Arc::clone(&sizes);
    mock_batch(&server, move |numbers| {
        let first = {
            let mut asked = asked.lock().unwrap();
            asked.push(numbers.len());
            asked.len() == 1
        };
        if first {
            failed_batch()
        } else {
            whole_batch(numbers)
        }
    })
    .await;
    let rest = RestReads::mock(&server, LISTED_AT).await;

    let mirror = sync_pulls(&server, ForceMode::None).await;

    let batch_sizes = { sizes.lock().unwrap().clone() };
    assert_eq!(batch_sizes, [20, 10, 10, 4]);
    let mut from_rest = 0;
    for number in 101..=125 {
        match mirror.pull(number).await.lines_added {
            70 => from_rest += 1,
            lines => assert_eq!(lines, 40, "pull {number} must come from a batch"),
        }
    }
    assert_eq!(from_rest, 1);
    rest.details.assert_calls_async(1).await;
    rest.reviews.assert_calls_async(1).await;
    rest.commits.assert_calls_async(1).await;
    rest.threads.assert_calls_async(1).await;
}

#[tokio::test]
async fn commits_by_an_author_without_a_github_account_are_read_over_rest() {
    let server = MockServer::start_async().await;
    mock_listed_pulls(&server, 101..=101).await;
    let rest = RestReads::mock(&server, LISTED_AT).await;
    let batch = mock_batch(&server, |_| {
        let mut pull = batched_pull(101, LISTED_AT);
        pull["commits"]["nodes"][0]["commit"]["author"]["user"] = json!(null);
        batch_answer(vec![pull])
    })
    .await;

    let mirror = sync_pulls(&server, ForceMode::None).await;

    assert_eq!(
        mirror.commit_shas(101).await,
        ["sha-101", "sha-101-second"],
        "the commits must come from REST"
    );
    assert_eq!(mirror.pull(101).await.lines_added, 40);
    assert_eq!(mirror.reviews(101).await[0].id, 1010);
    assert_eq!(mirror.threads(101).await[0].id, "thread-101");
    batch.assert_calls_async(1).await;
    rest.commits.assert_calls_async(1).await;
    rest.details.assert_calls_async(0).await;
    rest.reviews.assert_calls_async(0).await;
    rest.threads.assert_calls_async(0).await;
}

#[tokio::test]
async fn a_pull_github_refuses_in_a_batch_is_read_over_rest() {
    let server = MockServer::start_async().await;
    mock_listed_pulls(&server, 101..=102).await;
    let rest = RestReads::mock(&server, LISTED_AT).await;
    mock_batch(&server, |numbers| {
        let mut answer = whole_batch(numbers);
        if let Some(i) = numbers.iter().position(|number| *number == 101) {
            let alias = format!("p{i}");
            answer["data"]["repository"][&alias] = json!(null);
            answer["errors"] = json!([{
                "type": "NOT_FOUND",
                "path": ["repository", alias],
                "message": "Could not resolve to a PullRequest"
            }]);
        }
        answer
    })
    .await;

    let mirror = sync_pulls(&server, ForceMode::None).await;

    assert_eq!(mirror.pull(101).await.lines_added, 70);
    assert_eq!(mirror.reviews(101).await.len(), 2);
    assert_eq!(mirror.pull(102).await.lines_added, 40);
    assert_eq!(mirror.reviews(102).await.len(), 1);
    rest.details.assert_calls_async(1).await;
    rest.reviews.assert_calls_async(1).await;
    rest.commits.assert_calls_async(1).await;
    rest.threads.assert_calls_async(1).await;
}

#[tokio::test]
async fn a_batch_short_of_commits_is_repaired_over_rest() {
    let server = MockServer::start_async().await;
    mock_listed_pulls(&server, 101..=101).await;
    let rest = RestReads::mock(&server, LISTED_AT).await;
    let batch = mock_batch(&server, |_| {
        let mut pull = batched_pull(101, LISTED_AT);
        pull["commits"]["totalCount"] = json!(2);
        batch_answer(vec![pull])
    })
    .await;

    let mirror = sync_pulls(&server, ForceMode::None).await;

    assert_eq!(mirror.commit_shas(101).await, ["sha-101", "sha-101-second"]);
    batch.assert_calls_async(1).await;
    rest.details.assert_calls_async(1).await;
    rest.commits.assert_calls_async(1).await;
}

#[tokio::test]
async fn batches_stop_after_repeated_failures_and_every_pull_is_still_stored() {
    let server = MockServer::start_async().await;
    mock_listed_pulls(&server, 101..=125).await;
    let rest = RestReads::mock(&server, LISTED_AT).await;
    let sizes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let asked = Arc::clone(&sizes);
    mock_batch(&server, move |numbers| {
        asked.lock().unwrap().push(numbers.len());
        failed_batch()
    })
    .await;

    let mirror = sync_pulls(&server, ForceMode::None).await;

    let batch_sizes = { sizes.lock().unwrap().clone() };
    assert_eq!(batch_sizes, [20, 10, 5, 2, 1]);
    for number in 101..=125 {
        assert_eq!(mirror.pull(number).await.lines_added, 70);
        assert_eq!(mirror.reviews(number).await.len(), 2);
        assert_eq!(mirror.commits(number).await.len(), 2);
    }
    rest.details.assert_calls_async(25).await;
}

#[tokio::test]
async fn a_forced_full_sync_reads_every_pull_over_rest() {
    let server = MockServer::start_async().await;
    mock_listed_pulls(&server, 101..=102).await;
    let rest = RestReads::mock(&server, LISTED_AT).await;
    let batch = mock_batch(&server, whole_batch).await;

    let mirror = sync_pulls(&server, ForceMode::Full).await;

    for number in [101, 102] {
        assert_eq!(mirror.pull(number).await.lines_added, 70);
        assert_eq!(mirror.reviews(number).await.len(), 2);
    }
    batch.assert_calls_async(0).await;
    rest.details.assert_calls_async(2).await;
}

async fn mock_numbered_page<'a>(
    server: &'a MockServer,
    path: &'static str,
    page: &'static str,
    next: Option<u32>,
    body: serde_json::Value,
) -> httpmock::Mock<'a> {
    let next = next.map(|n| format!("<{}{path}?page={n}>; rel=\"next\"", server.base_url()));
    server
        .mock_async(move |when, then| {
            when.method("GET").path(path).query_param("page", page);
            let then = then.status(200);
            let then = match next {
                Some(next) => then.header("link", next),
                None => then,
            };
            then.json_body(body);
        })
        .await
}

fn closed_pulls(pulls: &[(i64, &str)]) -> serde_json::Value {
    pulls
        .iter()
        .map(|(number, updated_at)| pull(*number, *number, "closed", updated_at))
        .collect()
}

async fn mock_pull_details(server: &MockServer, pulls: &'static [(i64, &'static str)]) {
    mock_empty_list(server, "/repos/rust-lang/rust/pulls/comments").await;
    mock_pull_files(server).await;
    mock_batch(server, move |numbers| {
        let asked = pulls.iter().filter(|(number, _)| numbers.contains(number));
        batch_answer(
            asked
                .map(|(number, updated_at)| batched_pull(*number, updated_at))
                .collect(),
        )
    })
    .await;
}

#[tokio::test]
async fn a_sync_with_since_keeps_the_closed_pulls_older_than_it() {
    const PULLS: &[(i64, &str)] = &[(101, "2026-08-25T00:00:00Z"), (102, "2026-08-01T00:00:00Z")];
    let server = MockServer::start_async().await;
    mock_repository(&server).await;
    mock_pull_details(&server, PULLS).await;
    let page = mock_numbered_page(
        &server,
        "/repos/rust-lang/rust/pulls",
        "1",
        None,
        closed_pulls(PULLS),
    )
    .await;
    let pulls = SyncScope {
        pull_requests: true,
        ..SyncScope::none()
    };
    let mut mirror = Mirror::over(&server, scope_of(pulls)).await;

    mirror.sync(scope_of(pulls)).await;
    mirror.assert_last_sync_completed().await;
    assert_eq!(mirror.pull_numbers().await, [101, 102]);

    mirror.sync_since(scope_of(pulls), Some(SINCE)).await;
    mirror.assert_last_sync_completed().await;

    page.assert_calls_async(2).await;
    assert_eq!(
        mirror.pull_numbers().await,
        [101, 102],
        "102 is older than `since`, so this sync skips it but must not delete it"
    );
}

#[tokio::test]
async fn a_repeat_sync_stops_the_pull_walk_at_the_last_finished_sync() {
    const PATH: &str = "/repos/rust-lang/rust/pulls";
    let server = MockServer::start_async().await;
    mock_repository(&server).await;
    mock_pull_details(
        &server,
        &[
            (101, "2026-08-25T00:00:00Z"),
            (102, "2026-08-15T00:00:00Z"),
            (103, "2026-08-05T00:00:00Z"),
            (104, "2026-08-26T00:00:00Z"),
        ],
    )
    .await;
    let first_page_one = mock_numbered_page(
        &server,
        PATH,
        "1",
        Some(2),
        closed_pulls(&[(101, "2026-08-25T00:00:00Z")]),
    )
    .await;
    let page_two = mock_numbered_page(
        &server,
        PATH,
        "2",
        Some(3),
        closed_pulls(&[(102, "2026-08-15T00:00:00Z")]),
    )
    .await;
    let page_three = mock_numbered_page(
        &server,
        PATH,
        "3",
        None,
        closed_pulls(&[(103, "2026-08-05T00:00:00Z")]),
    )
    .await;
    let pulls = SyncScope {
        pull_requests: true,
        ..SyncScope::none()
    };
    let mut mirror = Mirror::over(&server, scope_of(pulls)).await;

    mirror.sync(scope_of(pulls)).await;
    mirror.assert_last_sync_completed().await;
    first_page_one.assert_calls_async(1).await;
    page_two.assert_calls_async(1).await;
    page_three.assert_calls_async(1).await;

    first_page_one.delete_async().await;
    let changed_page_one = mock_numbered_page(
        &server,
        PATH,
        "1",
        Some(2),
        closed_pulls(&[(104, "2026-08-26T00:00:00Z"), (101, "2026-08-25T00:00:00Z")]),
    )
    .await;
    mirror.sync(scope_of(pulls)).await;
    mirror.assert_last_sync_completed().await;

    changed_page_one.assert_calls_async(1).await;
    page_two.assert_calls_async(2).await;
    page_three.assert_calls_async(1).await;
    assert_eq!(mirror.pull_numbers().await, [101, 102, 103, 104]);
}

#[tokio::test]
async fn a_repeat_sync_stops_the_issue_events_walk_at_the_last_finished_sync() {
    const PATH: &str = "/repos/rust-lang/rust/issues/events";
    let server = MockServer::start_async().await;
    mock_repository(&server).await;
    mock_empty_list(&server, "/repos/rust-lang/rust/issues/comments").await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/issues");
            then.status(200).json_body(json!([{
                "id": 1, "number": 11, "title": "an issue", "state": "closed",
                "user": { "id": 71, "login": "alice", "type": "User" },
                "created_at": "2026-08-01T00:00:00Z", "updated_at": "2026-08-20T00:00:00Z",
                "closed_at": "2026-08-20T00:00:00Z",
                "html_url": "https://github.com/rust-lang/rust/issues/11"
            }]));
        })
        .await;
    let event = |id: i64, created_at: &str| {
        json!({
            "id": id, "event": "labeled",
            "actor": { "login": "grace" }, "label": { "name": "bug" },
            "commit_id": null, "created_at": created_at, "issue": { "number": 11 }
        })
    };
    let page_one = mock_numbered_page(
        &server,
        PATH,
        "1",
        Some(2),
        json!([
            event(1, "2026-08-25T00:00:00Z"),
            event(2, "2026-08-18T00:00:00Z"),
        ]),
    )
    .await;
    let page_two = mock_numbered_page(
        &server,
        PATH,
        "2",
        Some(3),
        json!([
            event(3, "2026-08-15T00:00:00Z"),
            event(4, "2026-08-12T00:00:00Z"),
        ]),
    )
    .await;
    let page_three = mock_numbered_page(
        &server,
        PATH,
        "3",
        None,
        json!([event(5, "2026-08-05T00:00:00Z")]),
    )
    .await;
    let issues = SyncScope {
        issues: true,
        ..SyncScope::none()
    };
    let mut mirror = Mirror::over(&server, scope_of(issues)).await;

    mirror.sync(scope_of(issues)).await;
    mirror.assert_last_sync_completed().await;
    page_three.assert_calls_async(1).await;

    mirror.sync(scope_of(issues)).await;
    mirror.assert_last_sync_completed().await;

    page_one.assert_calls_async(2).await;
    page_two.assert_calls_async(2).await;
    page_three.assert_calls_async(1).await;
}

#[tokio::test]
async fn a_repeat_sync_after_a_force_push_stores_the_commits_of_every_page() {
    const PATH: &str = "/repos/rust-lang/rust/commits";
    let server = MockServer::start_async().await;
    mock_repository(&server).await;
    mock_empty_list(&server, "/repos/rust-lang/rust/comments").await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path_matches(r"^/repos/rust-lang/rust/commits/[^/]+$");
            then.respond_with(|request| {
                let uri = request.uri();
                let sha = uri.path().rsplit('/').next().unwrap_or_default();
                json_response(&gh_commit(sha, "2026-08-19T00:00:00Z"))
            });
        })
        .await;
    let first_page_one = mock_numbered_page(
        &server,
        PATH,
        "1",
        None,
        json!([gh_commit("c1", "2026-08-19T00:00:00Z")]),
    )
    .await;
    let compare = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/compare/c1...c4");
            then.status(200).json_body(json!({
                "status": "diverged",
                "total_commits": 1,
                "commits": [gh_commit("c4", "2026-08-22T00:00:00Z")]
            }));
        })
        .await;
    let commits = SyncScope {
        commits: true,
        ..SyncScope::none()
    };
    let mut mirror = Mirror::over(&server, scope_of(commits)).await;

    mirror.sync(scope_of(commits)).await;
    mirror.assert_last_sync_completed().await;

    first_page_one.delete_async().await;
    let page_one = mock_numbered_page(
        &server,
        PATH,
        "1",
        Some(2),
        json!([
            gh_commit("c4", "2026-08-22T00:00:00Z"),
            gh_commit("c3", "2026-08-21T00:00:00Z"),
        ]),
    )
    .await;
    let page_two = mock_numbered_page(
        &server,
        PATH,
        "2",
        None,
        json!([gh_commit("c2", "2026-08-18T00:00:00Z")]),
    )
    .await;
    mirror.sync(scope_of(commits)).await;
    mirror.assert_last_sync_completed().await;

    compare.assert_calls_async(1).await;
    page_one.assert_calls_async(1).await;
    page_two.assert_calls_async(1).await;
    let mut stored: Vec<String> = mirror
        .service
        .list_commits(&mirror.ctx, OWNER, NAME, PageWindow::first(50), None)
        .await
        .expect("commits must list")
        .0
        .items
        .into_iter()
        .map(|commit| commit.sha)
        .collect();
    stored.sort_unstable();
    assert_eq!(
        stored,
        ["c2", "c3", "c4"],
        "both pages are stored, and c1, which the force push dropped, is gone"
    );
}
