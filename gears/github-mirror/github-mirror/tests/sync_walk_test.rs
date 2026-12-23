#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Arc;

use github_mirror::domain::ports::github::{ForceMode, GithubPort};
use github_mirror::domain::repo::{ListingFilter, PageWindow};
use github_mirror::domain::scope::{CollectionMode, CollectionScope, ScopeConfig, SyncScope};
use github_mirror::infra::github::client::GithubClient;
use httpmock::MockServer;
use serde_json::json;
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
        self.service
            .enqueue_sync(&self.ctx, OWNER, NAME, Some(scope), ForceMode::None, None)
            .await
            .expect("the sync must queue");
        assert_eq!(self.pump.drain(&self.service).await, 1);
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
