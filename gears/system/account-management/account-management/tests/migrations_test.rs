//! Schema-level tests for the m0006 audit-comments migration.
//!
//! Two contracts are pinned at the SQL layer:
//!
//! 1. **Data survival on `up`.** A `conversion_requests` row inserted
//!    against the pre-m0006 schema (i.e. only m0001..m0005 applied)
//!    keeps every column intact after m0006 lands, with the four new
//!    audit-comment columns surfacing as `NULL`. The promise documented
//!    on `m0006_add_conversion_audit_comments` — null-permissive
//!    `CHECK`, no backfill — would silently regress if a future
//!    backend-specific DDL fragment dropped or rewrote a column without
//!    preserving its value.
//!
//! 2. **`up` / `down` / `up` roundtrip idempotency.** Applying m0006,
//!    rolling it back via the `down` direction, and re-applying it
//!    leaves the audit-comment columns present and writable. Captures
//!    a class of regressions where `down()` half-drops columns (e.g.
//!    forgets one of the four), leaving the table in a state where the
//!    subsequent `up()` would fail with `duplicate column name`.
//!
//! The MySQL `DbErr::Custom(MYSQL_NOT_SUPPORTED)` rejection branch is
//! NOT exercised here. SeaORM's `mock` feature is not enabled in this
//! workspace (see top-level `Cargo.toml`), so we cannot construct a
//! `SchemaManager` reporting `DatabaseBackend::MySql` without a live
//! MySQL container. The behaviour is held by code review and by the
//! gear-level docstring on the m0006 source.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::doc_markdown)]

use sea_orm::{ConnectionTrait, Database, DatabaseConnection, Statement};
use sea_orm_migration::MigratorTrait;
use uuid::Uuid;

use account_management::Migrator;

const TENANT_ID: &str = "00000000-0000-0000-0000-00000000aaaa";
const REQ_ID: &str = "00000000-0000-0000-0000-00000000bbbb";
const REQUESTER: &str = "00000000-0000-0000-0000-00000000cccc";

async fn fresh_sqlite() -> DatabaseConnection {
    Database::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite")
}

fn stmt(db: &DatabaseConnection, sql: impl Into<String>) -> Statement {
    Statement::from_string(db.get_database_backend(), sql.into())
}

/// Seed one tenant row and one `Pending` conversion-request row using
/// raw SQL, bypassing the AM repos. The pre-m0006 schema does not
/// know about the audit-comment columns, so we deliberately do NOT
/// touch them — that is the whole point of test (1) below.
async fn seed_tenant_and_pending_conversion(db: &DatabaseConnection) {
    let tenant_type_uuid = Uuid::nil();
    db.execute_raw(stmt(
        db,
        format!(
            "INSERT INTO tenants (id, parent_id, name, status, self_managed, \
             tenant_type_uuid, depth) \
             VALUES ('{TENANT_ID}', NULL, 'root', 0, 0, '{tenant_type_uuid}', 0)"
        ),
    ))
    .await
    .expect("seed tenant");

    db.execute_raw(stmt(
        db,
        format!(
            "INSERT INTO conversion_requests \
             (id, tenant_id, parent_id, child_tenant_name, initiator_side, \
              target_mode, status, requested_by, expires_at) \
             VALUES \
             ('{REQ_ID}', '{TENANT_ID}', NULL, 'root', 1, 1, 0, '{REQUESTER}', \
              '2099-12-31T00:00:00Z')"
        ),
    ))
    .await
    .expect("seed pending conversion");
}

// ────────────────────────────────────────────────────────────────────
// Test 1: data survival on `up`
// ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn m0006_up_preserves_existing_conversion_rows() {
    let db = fresh_sqlite().await;

    // Apply m0001..m0005. The migration set has six entries today, so
    // `Some(5)` stops one short of m0006. If the migration set grows,
    // this constant MUST be revisited — the test asserts the schema
    // shape that holds *immediately before* m0006 lands.
    Migrator::up(&db, Some(5))
        .await
        .expect("apply m0001..m0005");

    seed_tenant_and_pending_conversion(&db).await;

    // Sanity check: the row is there and the audit-comment columns
    // are NOT yet on the schema. Probing one of them MUST fail.
    let probe = db
        .execute_raw(stmt(
            &db,
            "SELECT requested_comment FROM conversion_requests LIMIT 0",
        ))
        .await;
    assert!(
        probe.is_err(),
        "requested_comment column MUST NOT exist before m0006 — probe returned: {probe:?}"
    );

    // Apply m0006.
    Migrator::up(&db, None).await.expect("apply m0006");

    let row = db
        .query_one_raw(stmt(
            &db,
            format!(
                "SELECT id, tenant_id, child_tenant_name, initiator_side, \
                 target_mode, status, requested_by, requested_comment, \
                 approved_comment, cancelled_comment, rejected_comment \
                 FROM conversion_requests WHERE id = '{REQ_ID}'"
            ),
        ))
        .await
        .expect("post-up query")
        .expect("seeded row MUST survive m0006 up");

    // Every pre-m0006 column carries its seeded value verbatim.
    assert_eq!(row.try_get::<String>("", "id").unwrap(), REQ_ID);
    assert_eq!(row.try_get::<String>("", "tenant_id").unwrap(), TENANT_ID);
    assert_eq!(
        row.try_get::<String>("", "child_tenant_name").unwrap(),
        "root"
    );
    assert_eq!(row.try_get::<i16>("", "initiator_side").unwrap(), 1);
    assert_eq!(row.try_get::<i16>("", "target_mode").unwrap(), 1);
    assert_eq!(row.try_get::<i16>("", "status").unwrap(), 0);
    assert_eq!(
        row.try_get::<String>("", "requested_by").unwrap(),
        REQUESTER
    );

    // All four new columns surface as NULL on the pre-existing row —
    // m0006 promises no backfill.
    assert!(
        row.try_get::<Option<String>>("", "requested_comment")
            .unwrap()
            .is_none(),
        "requested_comment MUST be NULL on a pre-m0006 row"
    );
    assert!(
        row.try_get::<Option<String>>("", "approved_comment")
            .unwrap()
            .is_none(),
        "approved_comment MUST be NULL on a pre-m0006 row"
    );
    assert!(
        row.try_get::<Option<String>>("", "cancelled_comment")
            .unwrap()
            .is_none(),
        "cancelled_comment MUST be NULL on a pre-m0006 row"
    );
    assert!(
        row.try_get::<Option<String>>("", "rejected_comment")
            .unwrap()
            .is_none(),
        "rejected_comment MUST be NULL on a pre-m0006 row"
    );
}

// ────────────────────────────────────────────────────────────────────
// Test 2: up / down / up roundtrip
// ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn m0006_up_down_up_roundtrip_preserves_audit_columns() {
    let db = fresh_sqlite().await;

    // First up — apply every migration including m0006.
    Migrator::up(&db, None).await.expect("initial up");

    // Audit columns are on the schema.
    db.execute_raw(stmt(
        &db,
        "SELECT requested_comment, approved_comment, cancelled_comment, \
         rejected_comment FROM conversion_requests LIMIT 0",
    ))
    .await
    .expect("audit columns exist after first up");

    // Roll back every migration from the newest down to and including
    // m0006 (the audit columns under test). SeaORM's tracker
    // (`seaql_migrations`) rolls back newest-first, so the step count is
    // the number of migrations after m0005 — derived from the migration
    // list rather than spelled out, so a later migration does not silently
    // stop the rollback short of m0006.
    let steps_to_before_m0006 =
        u32::try_from(Migrator::migrations().len() - 5).expect("the migration count fits in u32");
    Migrator::down(&db, Some(steps_to_before_m0006))
        .await
        .expect("down to pre-m0006");

    let probe = db
        .execute_raw(stmt(
            &db,
            "SELECT requested_comment FROM conversion_requests LIMIT 0",
        ))
        .await;
    assert!(
        probe.is_err(),
        "audit columns MUST NOT exist after m0006 down — probe returned: {probe:?}"
    );

    // Re-apply m0006. A half-broken `down()` (e.g. dropping only three
    // of the four columns) would surface here as a `duplicate column
    // name` error on the re-add.
    Migrator::up(&db, None).await.expect("re-apply m0006");

    // Schema is back. Seed a fresh tenant + conversion and write into
    // the audit-comment column to confirm the CHECK constraint
    // accepts an in-range value end-to-end through the round trip.
    seed_tenant_and_pending_conversion(&db).await;
    db.execute_raw(stmt(
        &db,
        format!(
            "UPDATE conversion_requests SET requested_comment = 'why' \
             WHERE id = '{REQ_ID}'"
        ),
    ))
    .await
    .expect("write requested_comment after roundtrip");
    let row = db
        .query_one_raw(stmt(
            &db,
            format!(
                "SELECT requested_comment FROM conversion_requests \
                 WHERE id = '{REQ_ID}'"
            ),
        ))
        .await
        .expect("read")
        .expect("row exists");
    assert_eq!(
        row.try_get::<String>("", "requested_comment").unwrap(),
        "why",
        "audit column MUST round-trip a written value end-to-end after up/down/up"
    );
}

// ────────────────────────────────────────────────────────────────────
// m0010: user groups
// ────────────────────────────────────────────────────────────────────

const GROUP_ID: &str = "00000000-0000-0000-0000-00000000dddd";
const OTHER_GROUP_ID: &str = "00000000-0000-0000-0000-00000000eeee";

async fn insert_group(
    db: &DatabaseConnection,
    id: &str,
    name: &str,
    state: i16,
    version: i64,
    membership_revision: i64,
) -> Result<(), sea_orm::DbErr> {
    db.execute_raw(stmt(
        db,
        format!(
            "INSERT INTO user_groups \
             (tenant_id, id, name, name_key, state, version, membership_revision) \
             VALUES ('{TENANT_ID}', '{id}', '{name}', '{name}', {state}, {version}, \
                     {membership_revision})"
        ),
    ))
    .await
    .map(|_| ())
}

#[tokio::test]
async fn m0010_checks_name_state_and_versions() {
    let db = fresh_sqlite().await;
    Migrator::up(&db, None).await.expect("up");
    seed_tenant_and_pending_conversion(&db).await;

    let too_long = "n".repeat(256);
    for (what, name, state, version, membership_revision) in [
        ("blank name", "", 0, 1, 0),
        ("name of 256 characters", too_long.as_str(), 0, 1, 0),
        ("unknown state", "group", 2, 1, 0),
        ("version 0", "group", 0, 0, 0),
        ("negative membership revision", "group", 0, 1, -1),
    ] {
        let refused = insert_group(&db, GROUP_ID, name, state, version, membership_revision).await;
        assert!(refused.is_err(), "{what} MUST be refused");
    }

    let longest = "n".repeat(255);
    insert_group(&db, GROUP_ID, &longest, 1, 1, 0)
        .await
        .expect("255 characters and state deleting are valid");
}

#[tokio::test]
async fn m0010_keeps_a_group_id_unique_across_tenants() {
    let db = fresh_sqlite().await;
    Migrator::up(&db, None).await.expect("up");
    seed_tenant_and_pending_conversion(&db).await;
    let other_tenant = REQUESTER;
    db.execute_raw(stmt(
        &db,
        format!(
            "INSERT INTO tenants (id, parent_id, name, status, self_managed, \
             tenant_type_uuid, depth) \
             VALUES ('{other_tenant}', '{TENANT_ID}', 'child', 1, 0, '{TENANT_ID}', 1)"
        ),
    ))
    .await
    .expect("seed second tenant");
    insert_group(&db, GROUP_ID, "group", 0, 1, 0)
        .await
        .expect("first group");

    let repeated = db
        .execute_raw(stmt(
            &db,
            format!(
                "INSERT INTO user_groups \
                 (tenant_id, id, name, name_key, state, version, membership_revision) \
                 VALUES ('{other_tenant}', '{GROUP_ID}', 'group', 'group', 0, 1, 0)"
            ),
        ))
        .await;

    assert!(
        repeated.is_err(),
        "the same group id MUST be refused in another tenant"
    );
}

#[tokio::test]
async fn m0010_keeps_a_name_key_unique_in_its_tenant() {
    let db = fresh_sqlite().await;
    Migrator::up(&db, None).await.expect("up");
    seed_tenant_and_pending_conversion(&db).await;
    insert_group(&db, GROUP_ID, "group", 0, 1, 0)
        .await
        .expect("first group");

    let repeated = insert_group(&db, OTHER_GROUP_ID, "group", 1, 1, 0).await;

    assert!(
        repeated.is_err(),
        "a second group with the same name key MUST be refused, whatever its state"
    );
}

#[tokio::test]
async fn m0010_up_down_up_roundtrip() {
    let db = fresh_sqlite().await;
    Migrator::up(&db, None).await.expect("up");
    let steps_to_before_m0010 =
        u32::try_from(Migrator::migrations().len() - 9).expect("the migration count fits in u32");

    Migrator::down(&db, Some(steps_to_before_m0010))
        .await
        .expect("down to pre-m0010");
    for table in ["user_groups", "user_group_write_state"] {
        let probe = db
            .execute_raw(stmt(&db, format!("SELECT tenant_id FROM {table} LIMIT 0")))
            .await;
        assert!(probe.is_err(), "{table} MUST be gone after the rollback");
    }

    Migrator::up(&db, None).await.expect("up again");
    seed_tenant_and_pending_conversion(&db).await;
    insert_group(&db, OTHER_GROUP_ID, "group", 0, 1, 0)
        .await
        .expect("the table works after the round trip");
}

// ────────────────────────────────────────────────────────────────────
// m0011: operations of user groups
// ────────────────────────────────────────────────────────────────────

/// Insert a row of `user_group_operations` about a group that does not exist.
/// `key`, `hash` and `expires_at` are SQL expressions.
async fn insert_operation(
    db: &DatabaseConnection,
    key: &str,
    hash: &str,
    state: i16,
    expires_at: &str,
) -> Result<(), sea_orm::DbErr> {
    let id = Uuid::new_v4();
    db.execute_raw(stmt(
        db,
        format!(
            "INSERT INTO user_group_operations \
             (operation_id, tenant_id, group_id, operation, target, actor_id, actor_tenant_id, \
              replay_key, payload_hash, state, expires_at) \
             VALUES ('{id}', '{TENANT_ID}', '{id}', 'user_group_create', '', '{REQUESTER}', \
                     '{TENANT_ID}', {key}, {hash}, {state}, {expires_at})"
        ),
    ))
    .await
    .map(|_| ())
}

const HASH: &str = "zeroblob(32)";
const EXPIRY: &str = "'2026-12-25 10:00:00 +00:00'";

#[tokio::test]
async fn m0011_checks_key_hash_and_expiry() {
    let db = fresh_sqlite().await;
    Migrator::up(&db, None).await.expect("up");

    let too_long = format!("'{}'", "k".repeat(256));
    for (what, key, hash, state, expires_at) in [
        ("an empty key", "''", HASH, 1, EXPIRY),
        (
            "a key of 256 characters",
            too_long.as_str(),
            HASH,
            1,
            EXPIRY,
        ),
        ("a key without a hash", "'k'", "NULL", 1, EXPIRY),
        ("a hash without a key", "NULL", HASH, 1, EXPIRY),
        ("a short hash", "'k'", "zeroblob(31)", 1, EXPIRY),
        ("an unknown state", "'k'", HASH, 2, EXPIRY),
        (
            "an unfinished row with an expiry",
            "NULL",
            "NULL",
            0,
            EXPIRY,
        ),
        ("an unfinished row with a key", "'k'", HASH, 0, "NULL"),
    ] {
        let refused = insert_operation(&db, key, hash, state, expires_at).await;
        assert!(refused.is_err(), "{what} MUST be refused");
    }

    insert_operation(&db, "'k'", HASH, 1, EXPIRY)
        .await
        .expect("a stored answer");
    insert_operation(&db, "NULL", "NULL", 0, "NULL")
        .await
        .expect("an unfinished deletion");
    let change = async |changed: &str| {
        let sql = format!("UPDATE user_group_operations SET {changed}");
        db.execute_raw(stmt(&db, sql)).await
    };
    for (what, changed) in [
        ("no group", "group_id = NULL WHERE state = 0"),
        ("an outcome", "outcome = 1 WHERE state = 0"),
        ("an unknown outcome", "outcome = 2 WHERE state = 1"),
        (
            "an end without an expiry",
            "state = 1, outcome = 0 WHERE state = 0",
        ),
    ] {
        assert!(change(changed).await.is_err(), "{what} MUST be refused");
    }
    let end = format!("state = 1, expires_at = {EXPIRY}");
    let without_outcome = format!("{end} WHERE state = 0");
    let refused = change(&without_outcome).await;
    assert!(
        refused.is_err(),
        "an end without an outcome MUST be refused"
    );
    let ended = format!("{end}, outcome = 0 WHERE state = 0");
    change(&ended).await.expect("the end of a deletion");
}

/// The index is partial, so it says nothing about deletions that are over.
#[tokio::test]
async fn m0011_allows_one_unfinished_deletion_of_a_group() {
    let db = fresh_sqlite().await;
    Migrator::up(&db, None).await.expect("up");
    for _ in 0..2 {
        insert_operation(&db, "NULL", "NULL", 0, "NULL")
            .await
            .expect("two groups");
    }
    let same_group = format!("UPDATE user_group_operations SET group_id = '{TENANT_ID}'");

    let refused = db.execute_raw(stmt(&db, same_group.clone())).await;

    assert!(refused.is_err(), "a second one MUST be refused");
    let over =
        format!("UPDATE user_group_operations SET state = 1, outcome = 0, expires_at = {EXPIRY}");
    db.execute_raw(stmt(&db, over)).await.expect("over");
    let accepted = db.execute_raw(stmt(&db, same_group)).await;
    accepted.expect("any number of deletions that are over");
}

#[tokio::test]
async fn m0011_keeps_a_key_unique_but_not_its_absence() {
    let db = fresh_sqlite().await;
    Migrator::up(&db, None).await.expect("up");
    insert_operation(&db, "'k'", HASH, 1, EXPIRY)
        .await
        .expect("first use");

    let repeated = insert_operation(&db, "'k'", HASH, 1, EXPIRY).await;

    assert!(repeated.is_err(), "the same key MUST be refused");
    for _ in 0..2 {
        insert_operation(&db, "NULL", "NULL", 0, "NULL")
            .await
            .expect("rows without a key do not collide");
    }
}

#[tokio::test]
async fn m0011_up_down_up_roundtrip() {
    let db = fresh_sqlite().await;
    Migrator::up(&db, None).await.expect("up");
    let steps_to_before_m0011 =
        u32::try_from(Migrator::migrations().len() - 10).expect("the migration count fits in u32");

    Migrator::down(&db, Some(steps_to_before_m0011))
        .await
        .expect("down to pre-m0011");
    let probe = db
        .execute_raw(stmt(&db, "SELECT 1 FROM user_group_operations LIMIT 0"))
        .await;
    assert!(probe.is_err(), "the table MUST be gone after the rollback");

    Migrator::up(&db, None).await.expect("up again");
    insert_operation(&db, "'k'", HASH, 1, EXPIRY)
        .await
        .expect("the table works after the round trip");
}

// ────────────────────────────────────────────────────────────────────
// m0012: members of user groups and the grant mode
// ────────────────────────────────────────────────────────────────────

async fn insert_membership(
    db: &DatabaseConnection,
    tenant: &str,
    group: &str,
    user: &str,
) -> Result<(), sea_orm::DbErr> {
    db.execute_raw(stmt(
        db,
        format!(
            "INSERT INTO user_group_memberships (tenant_id, group_id, user_id) \
             VALUES ('{tenant}', '{group}', '{user}')"
        ),
    ))
    .await
    .map(|_| ())
}

async fn insert_grant_mode(
    db: &DatabaseConnection,
    id: i16,
    mode: i16,
) -> Result<(), sea_orm::DbErr> {
    db.execute_raw(stmt(
        db,
        format!("INSERT INTO user_group_grant_mode (id, mode) VALUES ({id}, {mode})"),
    ))
    .await
    .map(|_| ())
}

#[tokio::test]
async fn m0012_links_a_user_once_to_a_group_of_the_same_tenant() {
    let db = fresh_sqlite().await;
    Migrator::up(&db, None).await.expect("up");
    seed_tenant_and_pending_conversion(&db).await;
    insert_group(&db, GROUP_ID, "group", 0, 1, 0)
        .await
        .expect("group");
    insert_membership(&db, TENANT_ID, GROUP_ID, REQUESTER)
        .await
        .expect("the first link");

    for (what, tenant, group, user) in [
        ("a second link", TENANT_ID, GROUP_ID, REQUESTER),
        ("an unknown group", TENANT_ID, OTHER_GROUP_ID, REQUESTER),
        ("a group of another tenant", REQUESTER, GROUP_ID, REQUESTER),
    ] {
        let refused = insert_membership(&db, tenant, group, user).await;
        assert!(refused.is_err(), "{what} MUST be refused");
    }
    let orphaning = db
        .execute_raw(stmt(
            &db,
            format!("DELETE FROM user_groups WHERE id = '{GROUP_ID}'"),
        ))
        .await;
    assert!(orphaning.is_err(), "a group with a member MUST stay");
}

#[tokio::test]
async fn m0012_finds_the_groups_of_a_user_through_an_index() {
    let db = fresh_sqlite().await;
    Migrator::up(&db, None).await.expect("up");

    let plan = db
        .query_one_raw(stmt(
            &db,
            format!(
                "EXPLAIN QUERY PLAN SELECT group_id FROM user_group_memberships \
                 WHERE user_id = '{REQUESTER}' AND tenant_id = '{TENANT_ID}'"
            ),
        ))
        .await
        .expect("plan")
        .expect("one step");

    let step = plan.try_get::<String>("", "detail").expect("detail");
    assert!(
        step.contains("idx_user_group_memberships_user (user_id=? AND tenant_id=?)"),
        "{step}"
    );
}

async fn insert_removal(
    db: &DatabaseConnection,
    tenant: &str,
    group: &str,
    user: &str,
) -> Result<(), sea_orm::DbErr> {
    db.execute_raw(stmt(
        db,
        format!(
            "INSERT INTO user_group_removals \
             (tenant_id, group_id, user_id, revision, removed_at) \
             VALUES ('{tenant}', '{group}', '{user}', 1, CURRENT_TIMESTAMP)"
        ),
    ))
    .await
    .map(|_| ())
}

#[tokio::test]
async fn m0012_remembers_one_removal_for_each_pair_until_the_group_goes() {
    let db = fresh_sqlite().await;
    Migrator::up(&db, None).await.expect("up");
    seed_tenant_and_pending_conversion(&db).await;
    insert_group(&db, GROUP_ID, "group", 0, 1, 0)
        .await
        .expect("group");
    insert_removal(&db, TENANT_ID, GROUP_ID, REQUESTER)
        .await
        .expect("the first removal");

    for (what, tenant, group, user) in [
        ("a second row", TENANT_ID, GROUP_ID, REQUESTER),
        ("an unknown group", TENANT_ID, OTHER_GROUP_ID, REQUESTER),
        ("a group of another tenant", REQUESTER, GROUP_ID, REQUESTER),
    ] {
        let refused = insert_removal(&db, tenant, group, user).await;
        assert!(refused.is_err(), "{what} MUST be refused");
    }

    db.execute_raw(stmt(
        &db,
        format!("DELETE FROM user_groups WHERE id = '{GROUP_ID}'"),
    ))
    .await
    .expect("a removal does not hold the group");
    let left = db
        .query_all_raw(stmt(&db, "SELECT 1 FROM user_group_removals"))
        .await
        .expect("select");
    assert!(left.is_empty(), "the row goes with its group");
}

#[tokio::test]
async fn m0012_finds_the_old_removals_through_an_index() {
    let db = fresh_sqlite().await;
    Migrator::up(&db, None).await.expect("up");

    let plan = db
        .query_all_raw(stmt(
            &db,
            "EXPLAIN QUERY PLAN SELECT user_id FROM user_group_removals \
             WHERE julianday(removed_at) <= julianday('now') - 300.0 / 86400.0 \
             ORDER BY julianday(removed_at) LIMIT 256",
        ))
        .await
        .expect("plan");

    let steps: Vec<_> = plan
        .iter()
        .map(|step| step.try_get::<String>("", "detail").expect("detail"))
        .collect();
    let [step] = &*steps else {
        panic!("a sort or another step: {steps:?}");
    };
    assert!(
        step.contains("USING INDEX idx_user_group_removals_removed_at (<expr><?)"),
        "{step}"
    );
}

#[tokio::test]
async fn m0012_holds_one_known_grant_mode() {
    let db = fresh_sqlite().await;
    Migrator::up(&db, None).await.expect("up");

    for (what, id, mode) in [("another id", 2, 0), ("an unknown mode", 1, 3)] {
        let refused = insert_grant_mode(&db, id, mode).await;
        assert!(refused.is_err(), "{what} MUST be refused");
    }
    // Disabled, required and closing.
    for mode in 0..=2 {
        insert_grant_mode(&db, 1, mode).await.expect("a known mode");
        db.execute_raw(stmt(&db, "DELETE FROM user_group_grant_mode"))
            .await
            .expect("delete");
    }
    insert_grant_mode(&db, 1, 1).await.expect("the mode");

    let second = insert_grant_mode(&db, 1, 0).await;
    assert!(second.is_err(), "a second row MUST be refused");
}

#[tokio::test]
async fn m0012_up_down_up_roundtrip() {
    let db = fresh_sqlite().await;
    Migrator::up(&db, None).await.expect("up");
    let steps_to_before_m0012 =
        u32::try_from(Migrator::migrations().len() - 11).expect("the migration count fits in u32");

    Migrator::down(&db, Some(steps_to_before_m0012))
        .await
        .expect("down to pre-m0012");
    for table in [
        "user_group_memberships",
        "user_group_removals",
        "user_group_grant_mode",
    ] {
        let probe = db
            .execute_raw(stmt(&db, format!("SELECT 1 FROM {table} LIMIT 0")))
            .await;
        assert!(probe.is_err(), "{table} MUST be gone after the rollback");
    }
    db.execute_raw(stmt(&db, "SELECT 1 FROM user_groups LIMIT 0"))
        .await
        .expect("the groups stay");

    Migrator::up(&db, None).await.expect("up again");
    insert_grant_mode(&db, 1, 0)
        .await
        .expect("the table works after the round trip");
}

// ────────────────────────────────────────────────────────────────────
// m0013: the phase of a user deletion
// ────────────────────────────────────────────────────────────────────

/// How a release before m0013 records a deletion.
async fn insert_deletion_like_the_previous_release(db: &DatabaseConnection, user: &str) {
    let insert = format!(
        "INSERT INTO pending_user_deprovisions (tenant_id, user_id) \
         VALUES ('{TENANT_ID}', '{user}') ON CONFLICT DO NOTHING"
    );
    db.execute_raw(stmt(db, insert)).await.expect("insert");
}

/// `user_id`, `state` and whether the two other times are there, by user.
async fn deletions(db: &DatabaseConnection) -> Vec<(String, i16, bool, bool)> {
    let rows = "SELECT user_id, state, attempt_id IS NULL AND confirmed_at IS NULL AS untouched, \
                julianday('now') - julianday(updated_at) < 1.0 AS recent \
                FROM pending_user_deprovisions ORDER BY user_id";
    let rows = db.query_all_raw(stmt(db, rows)).await.expect("select");
    let column = |row: &sea_orm::QueryResult, name: &str| row.try_get("", name).expect("a flag");
    rows.iter()
        .map(|row| {
            (
                row.try_get("", "user_id").expect("user_id"),
                row.try_get("", "state").expect("state"),
                column(row, "untouched"),
                column(row, "recent"),
            )
        })
        .collect()
}

#[tokio::test]
async fn m0013_takes_the_records_of_the_previous_release_as_pending() {
    let db = fresh_sqlite().await;
    Migrator::up(&db, Some(12)).await.expect("m0001..m0012");
    let very_old = format!(
        "INSERT INTO pending_user_deprovisions (tenant_id, user_id, created_at) \
         VALUES ('{TENANT_ID}', 'before', '2025-01-01 00:00:00')"
    );
    db.execute_raw(stmt(&db, very_old)).await.expect("insert");

    Migrator::up(&db, None).await.expect("m0013");
    // A replica of that release still runs.
    insert_deletion_like_the_previous_release(&db, "beside").await;
    insert_deletion_like_the_previous_release(&db, "before").await;

    let expected = ["before", "beside"].map(|user| (user.to_owned(), 0, true, true));
    assert_eq!(deletions(&db).await, expected);
    let kept = "SELECT 1 FROM pending_user_deprovisions WHERE created_at = '2025-01-01 00:00:00'";
    let kept = db.query_one_raw(stmt(&db, kept)).await.expect("select");
    assert!(kept.is_some(), "the start of the deletion is kept");
}

#[tokio::test]
async fn m0013_checks_the_state_and_the_time_of_the_confirmation() {
    let db = fresh_sqlite().await;
    Migrator::up(&db, None).await.expect("up");
    for (state, confirmed_at, accepted) in [
        ("0", "NULL", true),
        ("1", "CURRENT_TIMESTAMP", true),
        ("2", "CURRENT_TIMESTAMP", true),
        // An attempt after a confirmation.
        ("0", "CURRENT_TIMESTAMP", true),
        ("1", "NULL", false),
        ("2", "NULL", false),
        ("3", "CURRENT_TIMESTAMP", false),
    ] {
        let user = Uuid::new_v4();
        let insert = format!(
            "INSERT INTO pending_user_deprovisions (tenant_id, user_id, state, confirmed_at) \
             VALUES ('{TENANT_ID}', '{user}', {state}, {confirmed_at})"
        );
        let inserted = db.execute_raw(stmt(&db, insert)).await;
        assert_eq!(
            inserted.is_ok(),
            accepted,
            "{state} {confirmed_at}: {inserted:?}"
        );
    }
}

/// The audit names a person with their tenant or not at all.
#[tokio::test]
async fn m0013_checks_that_the_requester_is_complete() {
    let db = fresh_sqlite().await;
    Migrator::up(&db, None).await.expect("up");
    for (actor_id, actor_tenant_id, accepted) in [
        ("NULL", "NULL", true),
        ("'person'", "'home'", true),
        ("'person'", "NULL", false),
        ("NULL", "'home'", false),
    ] {
        let user = Uuid::new_v4();
        let insert = format!(
            "INSERT INTO pending_user_deprovisions (tenant_id, user_id, actor_id, \
             actor_tenant_id) \
             VALUES ('{TENANT_ID}', '{user}', {actor_id}, {actor_tenant_id})"
        );
        let inserted = db.execute_raw(stmt(&db, insert)).await;
        assert_eq!(
            inserted.is_ok(),
            accepted,
            "{actor_id} {actor_tenant_id}: {inserted:?}"
        );
    }
}

#[tokio::test]
async fn m0013_down_forgets_what_is_completed_and_keeps_the_rest() {
    let db = fresh_sqlite().await;
    Migrator::up(&db, None).await.expect("up");
    for state in 0..=2 {
        let insert = format!(
            "INSERT INTO pending_user_deprovisions (tenant_id, user_id, state, confirmed_at) \
             VALUES ('{TENANT_ID}', 'state {state}', {state}, CURRENT_TIMESTAMP)"
        );
        db.execute_raw(stmt(&db, insert)).await.expect("insert");
    }
    let steps_to_before_m0013 =
        u32::try_from(Migrator::migrations().len() - 12).expect("the migration count fits in u32");

    Migrator::down(&db, Some(steps_to_before_m0013))
        .await
        .expect("down to pre-m0013");
    let probe = "SELECT state FROM pending_user_deprovisions LIMIT 0";
    let probe = db.execute_raw(stmt(&db, probe)).await;
    assert!(probe.is_err(), "the column MUST be gone after the rollback");
    insert_deletion_like_the_previous_release(&db, "state 3").await;

    Migrator::up(&db, None).await.expect("up again");
    let expected = ["state 0", "state 1", "state 3"].map(|user| (user.to_owned(), 0, true, true));
    assert_eq!(deletions(&db).await, expected);
}
