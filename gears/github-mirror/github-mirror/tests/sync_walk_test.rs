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
    ScopeConfig {
        objects,
        collection: CollectionScope {
            actions: CollectionMode::None,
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
    let service =
        common::service_with_github(common::inmem_db().await, &server.base_url(), github);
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
    all_three.assert_calls_async(1).await;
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
    third_page.assert_calls_async(1).await;
    fourth_page.assert_calls_async(0).await;
}
