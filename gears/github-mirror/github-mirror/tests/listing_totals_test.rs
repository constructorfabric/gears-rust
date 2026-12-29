#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Arc;

use github_mirror::api::rest::routes::ConcreteService;
use github_mirror::domain::ports::github::{
    CommitDetail, CommitListing, DeclaredCounts, PullDetail, PullListing,
};
use github_mirror::domain::repo::{CommitRecord, PullRequestRecord, RepoRecord, SyncWriter};
use github_mirror::infra::storage::sea_orm_repo::SeaOrmSyncWriter;
use toolkit_db::DBProvider;
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

const REPO_ID: i64 = 900;
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn repo_record() -> RepoRecord {
    RepoRecord {
        node_id: None,
        id: REPO_ID,
        owner: "acme".to_owned(),
        name: "widget".to_owned(),
        full_name: "acme/widget".to_owned(),
        default_branch: "main".to_owned(),
        private: false,
        pushed_at: None,
        stars: 0,
        forks: 0,
        description: None,
        clone_url: None,
    }
}

fn pull(title: &str, lines_added: i64, lines_removed: i64) -> PullRequestRecord {
    PullRequestRecord {
        author_login: Some("alice".to_owned()),
        author_json: None,
        assignees_json: None,
        labels_json: None,
        comments_count: None,
        locked: None,
        requested_reviewers_json: None,
        node_id: None,
        id: 9_007,
        repo_id: REPO_ID,
        number: 7,
        title: title.to_owned(),
        body: None,
        state: "open".to_owned(),
        draft: false,
        merged: false,
        head_sha: Some("abc123".to_owned()),
        base_sha: Some("def456".to_owned()),
        lines_added,
        lines_removed,
        created_at: "2026-08-20T00:00:00Z".to_owned(),
        updated_at: "2026-08-21T00:00:00Z".to_owned(),
        closed_at: None,
        merged_at: None,
        html_url: Some("https://github.com/acme/widget/pull/7".to_owned()),
        head_ref: Some("feature".to_owned()),
        base_ref: Some("main".to_owned()),
    }
}

fn commit(message: &str, additions: i64, deletions: i64) -> CommitRecord {
    CommitRecord {
        repo_id: REPO_ID,
        sha: SHA.to_owned(),
        message: message.to_owned(),
        author_login: Some("alice".to_owned()),
        committer_login: Some("alice".to_owned()),
        authored_at: Some("2026-08-20T00:00:00Z".to_owned()),
        committed_at: Some("2026-08-20T00:00:00Z".to_owned()),
        additions,
        deletions,
        html_url: Some(format!("https://github.com/acme/widget/commit/{SHA}")),
    }
}

async fn mirror(ctx: &SecurityContext) -> (Arc<ConcreteService>, SeaOrmSyncWriter) {
    let db = common::inmem_db().await;
    let service = common::service_over(db.clone(), "https://api.github.com");
    service
        .upsert_repo(ctx, repo_record())
        .await
        .expect("repo seed must succeed");
    (
        service,
        SeaOrmSyncWriter::new(Arc::new(DBProvider::new(db))),
    )
}

#[tokio::test]
async fn a_pull_listing_write_keeps_the_refined_line_totals() {
    let ctx = common::caller_in(Uuid::new_v4());
    let tenant = ctx.subject_tenant_id();
    let scope = AccessScope::for_tenant(tenant);
    let (service, writer) = mirror(&ctx).await;

    writer
        .write_pull_detail(
            &scope,
            tenant,
            REPO_ID,
            PullDetail {
                pull_request: pull("Add widgets", 120, 30),
                reviews: Vec::new(),
                files: Vec::new(),
                commits: Vec::new(),
                review_threads: Vec::new(),
                review_threads_complete: true,
                declared: DeclaredCounts::default(),
                contributors: Vec::new(),
            },
        )
        .await
        .expect("the detail write must succeed");
    writer
        .write_pull_listing(
            &scope,
            tenant,
            REPO_ID,
            PullListing {
                pull_requests: vec![pull("Add more widgets", 0, 0)],
                ..PullListing::default()
            },
        )
        .await
        .expect("the listing write must succeed");

    let stored = service
        .get_pull_request(&ctx, "acme", "widget", 7)
        .await
        .expect("the pull must be stored");
    assert_eq!(stored.title, "Add more widgets", "the listing write landed");
    assert_eq!(
        (stored.lines_added, stored.lines_removed),
        (120, 30),
        "a listing carries no line totals, so it must keep the refined ones"
    );
}

#[tokio::test]
async fn a_pull_listing_write_keeps_the_refined_comment_count() {
    let ctx = common::caller_in(Uuid::new_v4());
    let tenant = ctx.subject_tenant_id();
    let scope = AccessScope::for_tenant(tenant);
    let (service, writer) = mirror(&ctx).await;

    writer
        .write_pull_detail(
            &scope,
            tenant,
            REPO_ID,
            PullDetail {
                pull_request: PullRequestRecord {
                    comments_count: Some(5),
                    ..pull("Add widgets", 120, 30)
                },
                reviews: Vec::new(),
                files: Vec::new(),
                commits: Vec::new(),
                review_threads: Vec::new(),
                review_threads_complete: true,
                declared: DeclaredCounts::default(),
                contributors: Vec::new(),
            },
        )
        .await
        .expect("the detail write must succeed");
    writer
        .write_pull_listing(
            &scope,
            tenant,
            REPO_ID,
            PullListing {
                pull_requests: vec![pull("Add more widgets", 0, 0)],
                ..PullListing::default()
            },
        )
        .await
        .expect("the listing write must succeed");

    let stored = service
        .get_pull_request(&ctx, "acme", "widget", 7)
        .await
        .expect("the pull must be stored");
    assert_eq!(stored.title, "Add more widgets", "the listing write landed");
    assert_eq!(
        stored.comments_count,
        Some(5),
        "a listing carries no comment count, so it must keep the refined one"
    );
}

#[tokio::test]
async fn a_commit_listing_write_keeps_the_refined_line_totals() {
    let ctx = common::caller_in(Uuid::new_v4());
    let tenant = ctx.subject_tenant_id();
    let scope = AccessScope::for_tenant(tenant);
    let (service, writer) = mirror(&ctx).await;

    writer
        .write_commit_detail(
            &scope,
            tenant,
            CommitDetail {
                commit: commit("Add widgets", 40, 8),
                files: Vec::new(),
                statuses: Vec::new(),
                check_runs: Vec::new(),
            },
        )
        .await
        .expect("the detail write must succeed");
    writer
        .write_commit_listing(
            &scope,
            tenant,
            REPO_ID,
            CommitListing {
                commits: vec![commit("Add widgets, reworded", 0, 0)],
                ..CommitListing::default()
            },
        )
        .await
        .expect("the listing write must succeed");

    let stored = service
        .get_commit(&ctx, "acme", "widget", SHA)
        .await
        .expect("the commit must be stored");
    assert_eq!(
        stored.message, "Add widgets, reworded",
        "the listing write landed"
    );
    assert_eq!(
        (stored.additions, stored.deletions),
        (40, 8),
        "a listing carries no line totals, so it must keep the refined ones"
    );
}
