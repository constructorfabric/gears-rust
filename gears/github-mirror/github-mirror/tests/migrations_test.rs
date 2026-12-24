#![allow(clippy::unwrap_used, clippy::expect_used)]

use github_mirror::infra::storage::migrations::Migrator;
use sea_orm_migration::sea_orm::{ConnectionTrait, Database, DbBackend, Statement};
use sea_orm_migration::{MigratorTrait, SchemaManager};

#[tokio::test]
async fn migrations_apply_and_roll_back_on_a_clean_database() {
    let conn = Database::connect("sqlite::memory:")
        .await
        .expect("in-memory database must connect");

    Migrator::up(&conn, None).await.expect("up must succeed");

    let manager = SchemaManager::new(&conn);
    for table in [
        "gm_repositories",
        "gm_issues",
        "gm_pull_requests",
        "gm_commits",
        "gm_comments",
        "gm_review_comments",
        "gm_reviews",
        "gm_labels",
        "gm_milestones",
        "gm_releases",
        "gm_branches",
        "gm_contributors",
        "gm_workflow_runs",
        "gm_pull_request_files",
        "gm_tags",
        "gm_commit_files",
        "gm_review_threads",
        "gm_commit_comments",
        "gm_issue_events",
        "gm_deployments",
        "gm_pull_request_commits",
        "gm_commit_statuses",
        "gm_workflow_jobs",
        "gm_issue_reactions",
        "gm_check_runs",
        "gm_issue_timeline",
        "gm_sync_sessions",
        "gm_sync_watermarks",
        "gm_entity_fingerprints",
        "gm_http_cache",
        "gm_logical_conversations",
    ] {
        assert!(
            manager.has_table(table).await.unwrap(),
            "{table} must exist after up()"
        );
    }

    for (table, column) in [
        ("gm_repositories", "clone_url"),
        ("gm_pull_requests", "html_url"),
        ("gm_pull_requests", "head_ref"),
        ("gm_pull_requests", "base_ref"),
        ("gm_review_comments", "position"),
        ("gm_review_comments", "original_position"),
    ] {
        assert!(
            manager.has_column(table, column).await.unwrap(),
            "{table}.{column} must exist after up()"
        );
    }

    for table in ["gm_issues", "gm_pull_requests", "gm_commits", "gm_labels"] {
        assert!(
            manager.has_column(table, "extracted_at").await.unwrap(),
            "{table}.extracted_at must exist after up()"
        );
    }

    assert!(
        manager
            .has_column("gm_releases", "assets_json")
            .await
            .unwrap(),
        "gm_releases.assets_json must exist after up()"
    );

    // The sync engine's own tables: `has_table` cannot tell a table that
    // carries what the repositories read from one that was created with a
    // column missing or misspelled, so every column production code names is
    // asserted here.
    for (table, column) in [
        ("gm_sync_sessions", "id"),
        ("gm_sync_sessions", "repo_full_name"),
        ("gm_sync_sessions", "repo_id"),
        ("gm_sync_sessions", "status"),
        ("gm_sync_sessions", "progress_percent"),
        ("gm_sync_sessions", "error"),
        ("gm_sync_sessions", "summary_json"),
        ("gm_sync_sessions", "created_at"),
        ("gm_sync_sessions", "started_at"),
        ("gm_sync_sessions", "ended_at"),
        ("gm_sync_watermarks", "repo_id"),
        ("gm_sync_watermarks", "family"),
        ("gm_sync_watermarks", "last_seen_updated_at"),
        ("gm_sync_watermarks", "stage_etags"),
        ("gm_sync_watermarks", "sweep_in_progress"),
        ("gm_sync_watermarks", "candidate_high_water"),
        ("gm_entity_fingerprints", "repo_id"),
        ("gm_entity_fingerprints", "family"),
        ("gm_entity_fingerprints", "entity_id"),
        ("gm_entity_fingerprints", "fingerprint"),
        ("gm_entity_fingerprints", "updated_at"),
        ("gm_entity_fingerprints", "node_id"),
        ("gm_entity_fingerprints", "child_counts_hash"),
        ("gm_entity_fingerprints", "last_refined_at"),
        ("gm_entity_fingerprints", "refinement_status"),
        ("gm_http_cache", "cache_key"),
        ("gm_http_cache", "url"),
        ("gm_http_cache", "status"),
        ("gm_http_cache", "etag"),
        ("gm_http_cache", "last_modified"),
        ("gm_http_cache", "next_page"),
        ("gm_http_cache", "body"),
        ("gm_http_cache", "compression"),
        ("gm_http_cache", "content_hash"),
        ("gm_http_cache", "fetched_at"),
    ] {
        assert!(
            manager.has_column(table, column).await.unwrap(),
            "{table}.{column} must exist after up()"
        );
    }

    for table in [
        "gm_sync_sessions",
        "gm_sync_watermarks",
        "gm_entity_fingerprints",
        "gm_http_cache",
        "gm_logical_conversations",
    ] {
        assert!(
            manager.has_column(table, "tenant_id").await.unwrap(),
            "{table}.tenant_id must exist after up(): every read is scoped by it"
        );
    }

    for (table, column) in [
        ("gm_review_comments", "pull_request_review_id"),
        ("gm_review_comments", "line"),
        ("gm_review_comments", "side"),
        ("gm_review_comments", "subject_type"),
        ("gm_pull_request_files", "patch"),
        ("gm_repositories", "node_id"),
        ("gm_issues", "node_id"),
        ("gm_pull_requests", "node_id"),
        ("gm_issues", "author_login"),
        ("gm_issues", "author_json"),
        ("gm_pull_requests", "author_json"),
        ("gm_issues", "labels_json"),
        ("gm_pull_requests", "requested_reviewers_json"),
        ("gm_sync_sessions", "updated_at"),
    ] {
        assert!(
            manager.has_column(table, column).await.unwrap(),
            "{table}.{column} must exist after up()"
        );
    }

    for column in ["roles", "first_seen_at", "last_seen_at"] {
        assert!(
            manager.has_column("gm_contributors", column).await.unwrap(),
            "gm_contributors.{column} must exist after up()"
        );
    }

    for migration in Migrator::migrations().iter().rev() {
        migration.down(&manager).await.expect("down must succeed");
    }

    for table in [
        "gm_repositories",
        "gm_issues",
        "gm_pull_requests",
        "gm_commits",
        "gm_comments",
        "gm_review_comments",
        "gm_reviews",
        "gm_labels",
        "gm_milestones",
        "gm_releases",
        "gm_branches",
        "gm_contributors",
        "gm_workflow_runs",
        "gm_pull_request_files",
        "gm_tags",
        "gm_commit_files",
        "gm_review_threads",
        "gm_commit_comments",
        "gm_issue_events",
        "gm_deployments",
        "gm_pull_request_commits",
        "gm_commit_statuses",
        "gm_workflow_jobs",
        "gm_issue_reactions",
        "gm_check_runs",
        "gm_issue_timeline",
        "gm_sync_sessions",
        "gm_sync_watermarks",
        "gm_entity_fingerprints",
        "gm_repo_sync_status",
        "gm_http_cache",
        "gm_logical_conversations",
    ] {
        assert!(
            !manager.has_table(table).await.unwrap(),
            "{table} must be gone after down()"
        );
    }
}

#[tokio::test]
async fn the_credential_binding_columns_come_and_go_with_their_migration() {
    let conn = Database::connect("sqlite::memory:")
        .await
        .expect("in-memory database must connect");
    Migrator::up(&conn, None).await.expect("up must succeed");
    let manager = SchemaManager::new(&conn);
    let session_columns = [
        "scope_json",
        "since",
        "credential_key",
        "credential_key_is_candidate",
    ];

    assert!(
        manager
            .has_column("gm_active_syncs", "credential_key")
            .await
            .unwrap(),
        "gm_active_syncs.credential_key must exist after up()"
    );
    for column in session_columns {
        assert!(
            manager
                .has_column("gm_sync_sessions", column)
                .await
                .unwrap(),
            "gm_sync_sessions.{column} must exist after up()"
        );
    }
    assert!(
        manager.has_table("gm_repo_sync_status").await.unwrap(),
        "m0006 leaves gm_repo_sync_status in place, so a rollback loses nothing"
    );
    assert!(
        manager
            .has_column("gm_sync_watermarks", "page1_etag")
            .await
            .unwrap(),
        "m0006 leaves gm_sync_watermarks.page1_etag in place, so a rollback loses nothing"
    );

    Migrator::down(&conn, Some(1))
        .await
        .expect("m0006 must roll back");
    assert!(
        manager
            .has_column("gm_sync_watermarks", "page1_etag")
            .await
            .unwrap(),
        "m0006's down() must leave gm_sync_watermarks.page1_etag in place"
    );
    for column in ["credential_key", "credential_key_pending", "scope_json"] {
        assert!(
            manager
                .has_column("gm_repo_sync_status", column)
                .await
                .unwrap(),
            "m0006's down() must leave gm_repo_sync_status.{column} in place"
        );
    }
    for column in session_columns {
        assert!(
            !manager
                .has_column("gm_sync_sessions", column)
                .await
                .unwrap(),
            "gm_sync_sessions.{column} must be gone after m0006's down()"
        );
    }

    Migrator::down(&conn, Some(1))
        .await
        .expect("m0005 must roll back");
    assert!(
        !manager
            .has_column("gm_repo_sync_status", "scope_json")
            .await
            .unwrap(),
        "gm_repo_sync_status.scope_json must be gone after m0005's down()"
    );

    Migrator::down(&conn, Some(1))
        .await
        .expect("m0004 must roll back");
    assert!(
        !manager
            .has_column("gm_repo_sync_status", "credential_key_pending")
            .await
            .unwrap(),
        "gm_repo_sync_status.credential_key_pending must be gone after m0004's down()"
    );
    assert!(
        manager
            .has_column("gm_repo_sync_status", "credential_key")
            .await
            .unwrap(),
        "m0004's down() must leave m0003's column"
    );

    Migrator::down(&conn, Some(1))
        .await
        .expect("m0003 must roll back");
    for table in ["gm_repo_sync_status", "gm_active_syncs"] {
        assert!(
            !manager.has_column(table, "credential_key").await.unwrap(),
            "{table}.credential_key must be gone after m0003's down()"
        );
    }
}

#[tokio::test]
async fn the_credential_binding_migration_carries_on_after_a_partial_run() {
    let conn = Database::connect("sqlite::memory:")
        .await
        .expect("in-memory database must connect");
    Migrator::up(&conn, Some(2))
        .await
        .expect("the first two migrations must apply");
    // A run of m0003 that stopped after its first ALTER TABLE: the column is
    // there, the migration is not recorded.
    conn.execute_unprepared("ALTER TABLE gm_repo_sync_status ADD COLUMN credential_key TEXT")
        .await
        .expect("the column must add");

    Migrator::up(&conn, None)
        .await
        .expect("the retry must carry on past the column it already added");
    let manager = SchemaManager::new(&conn);
    for table in ["gm_repo_sync_status", "gm_active_syncs"] {
        assert!(
            manager.has_column(table, "credential_key").await.unwrap(),
            "{table}.credential_key must exist after the retry"
        );
    }
}

/// `id`, `repo_id`, `credential_key`, `credential_key_is_candidate`,
/// `scope_json`, `created_at`, `started_at` of one session.
type SessionTerms = (
    String,
    Option<i64>,
    Option<String>,
    bool,
    Option<String>,
    String,
    Option<String>,
);

#[tokio::test]
async fn m0006_puts_the_terms_on_the_newest_accepted_session_and_pads_whole_second_times() {
    let conn = Database::connect("sqlite::memory:")
        .await
        .expect("in-memory database must connect");
    Migrator::up(&conn, Some(5))
        .await
        .expect("m0001 to m0005 must apply");
    conn.execute_unprepared(
        "INSERT INTO gm_repo_sync_status \
         (tenant_id, repo_full_name, repo_id, status, last_session_id, credential_key, credential_key_pending, scope_json) VALUES \
         ('t1', 'acme/api', 42, 'in_progress', 'refused', 'bound-key', 'new-key', '{\"objects\":\"issues\"}'), \
         ('t2', 'acme/api', 77, 'in_progress', 't2-stopped', 't2-bound-key', 't2-new-key', '{\"objects\":\"commits\"}')",
    )
    .await
    .expect("the run status must insert");
    conn.execute_unprepared(
        "INSERT INTO gm_sync_sessions \
         (tenant_id, id, repo_full_name, status, created_at, started_at, ended_at, updated_at) VALUES \
         ('t1', 'finished', 'acme/api', 'complete', '2026-12-01T10:00:00Z', '2026-12-01T10:00:01Z', '2026-12-01T10:05:00Z', '2026-12-01T10:05:00Z'), \
         ('t1', 'stopped', 'acme/api', 'interrupted', '2026-12-02T10:00:00Z', '2026-12-02T10:00:01Z', '2026-12-02T10:03:00Z', '2026-12-02T10:03:00Z'), \
         ('t1', 'refused', 'acme/api', 'failed', '2026-12-03T10:00:00.123456Z', NULL, '2026-12-03T10:00:00.123456Z', '2026-12-03T10:00:00.123456Z'), \
         ('t2', 't2-finished', 'acme/api', 'complete', '2026-12-04T10:00:00Z', '2026-12-04T10:00:01Z', '2026-12-04T10:05:00Z', '2026-12-04T10:05:00Z'), \
         ('t2', 't2-stopped', 'acme/api', 'interrupted', '2026-12-05T10:00:00Z', '2026-12-05T10:00:01Z', '2026-12-05T10:03:00Z', '2026-12-05T10:03:00Z')",
    )
    .await
    .expect("the sessions must insert");

    Migrator::up(&conn, None).await.expect("m0006 must apply");

    let rows = conn
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT id, repo_id, credential_key, credential_key_is_candidate, scope_json, created_at, started_at \
             FROM gm_sync_sessions ORDER BY created_at",
        ))
        .await
        .expect("the sessions must read");
    let sessions: Vec<SessionTerms> = rows
        .iter()
        .map(|row| {
            (
                row.try_get("", "id").unwrap(),
                row.try_get("", "repo_id").unwrap(),
                row.try_get("", "credential_key").unwrap(),
                row.try_get("", "credential_key_is_candidate").unwrap(),
                row.try_get("", "scope_json").unwrap(),
                row.try_get("", "created_at").unwrap(),
                row.try_get("", "started_at").unwrap(),
            )
        })
        .collect();
    assert_eq!(
        sessions,
        vec![
            (
                "finished".to_owned(),
                Some(42),
                Some("bound-key".to_owned()),
                false,
                None,
                "2026-12-01T10:00:00.000000Z".to_owned(),
                Some("2026-12-01T10:00:01.000000Z".to_owned()),
            ),
            (
                "stopped".to_owned(),
                Some(42),
                Some("new-key".to_owned()),
                true,
                Some(r#"{"objects":"issues"}"#.to_owned()),
                "2026-12-02T10:00:00.000000Z".to_owned(),
                Some("2026-12-02T10:00:01.000000Z".to_owned()),
            ),
            (
                "refused".to_owned(),
                Some(42),
                Some("bound-key".to_owned()),
                false,
                None,
                "2026-12-03T10:00:00.123456Z".to_owned(),
                None,
            ),
            (
                "t2-finished".to_owned(),
                Some(77),
                Some("t2-bound-key".to_owned()),
                false,
                None,
                "2026-12-04T10:00:00.000000Z".to_owned(),
                Some("2026-12-04T10:00:01.000000Z".to_owned()),
            ),
            (
                "t2-stopped".to_owned(),
                Some(77),
                Some("t2-new-key".to_owned()),
                true,
                Some(r#"{"objects":"commits"}"#.to_owned()),
                "2026-12-05T10:00:00.000000Z".to_owned(),
                Some("2026-12-05T10:00:01.000000Z".to_owned()),
            ),
        ],
        "every session gets its own tenant's repository id and bound key; the pending key and \
         the scope go to that tenant's newest accepted session, not the refused one; \
         whole-second times gain six digits"
    );
}
