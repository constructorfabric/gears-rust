//! A report computed from a request, and its row inserted once into a
//! `SQLite` file the gear's migrations created.

use sea_orm::entity::prelude::DateTimeUtc;
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use tempfile::TempDir;
use toolkit::contracts::DatabaseCapability;
use toolkit_db::legacy::DbExt;
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::secure::AccessScope;
use uuid::{Uuid, uuid};

use reports_sdk::ReportRequestedV1;

use super::{NewReport, ReportOf, report_row};
use crate::ReportsGear;
use crate::domain::{Report, ReportCursor, ReportPage};
use crate::worker::ReplicaId;

const REPORT: Uuid = uuid!("f5300000-0000-4000-8000-0000000000a1");
const TENANT: Uuid = uuid!("a0000000-0000-4000-8000-000000000001");
const OWNER: Uuid = uuid!("11000000-0000-4000-8000-000000000001");

/// One `reports` row as `SQLite` returns it, in column order.
type StoredReport = (Uuid, Uuid, Uuid, i64, i64, i64, String, DateTimeUtc);

fn replica() -> ReplicaId {
    ReplicaId::try_new("reports-worker-0".to_owned()).expect("a valid replica id")
}

fn completed_at() -> DateTimeUtc {
    "2026-12-02T10:30:00Z".parse().expect("an RFC 3339 instant")
}

#[test]
fn a_report_totals_the_largest_amounts_without_overflow() {
    let request = ReportOf {
        tenant: TENANT,
        owner: OWNER,
        report: REPORT,
    };
    let amounts = ReportRequestedV1 {
        travel_cents: u32::MAX,
        meals_cents: u32::MAX,
    };

    let report = NewReport::compute(request, &amounts, &replica());

    assert_eq!(
        report,
        NewReport {
            report_id: REPORT,
            tenant_id: TENANT,
            owner_id: OWNER,
            travel_cents: u32::MAX,
            meals_cents: u32::MAX,
            total_cents: 8_589_934_590,
            handled_by: replica(),
            // The clock is read inside `compute`; read back.
            completed_at: report.completed_at,
        }
    );
}

#[tokio::test]
async fn a_report_row_is_inserted_once_and_a_second_insert_finds_it() {
    let dir = TempDir::new().expect("a temp dir");
    let dsn = format!(
        "{}?mode=rwc",
        toolkit_db::sqlite_file_dsn(&dir.path().join("reports.db"))
            .expect("SQLite test path is UTF-8")
    );
    let db = toolkit_db::connect_db(&dsn, toolkit_db::ConnectOpts::default())
        .await
        .expect("connect sqlite");
    run_migrations_for_testing(&db, ReportsGear::default().migrations())
        .await
        .expect("the gear's migrations apply");
    let report = NewReport {
        report_id: REPORT,
        tenant_id: TENANT,
        owner_id: OWNER,
        travel_cents: 12_000,
        meals_cents: 3_500,
        total_cents: 15_500,
        handled_by: replica(),
        completed_at: completed_at(),
    };

    let mut inserted = Vec::new();
    for _ in 0..2 {
        let report = report.clone();
        let first_time = db
            .transaction_ref(|tx| {
                Box::pin(async move {
                    report
                        .insert_if_absent(tx)
                        .await
                        .map_err(|error| toolkit_db::DbError::Other(anyhow::anyhow!(error)))
                })
            })
            .await
            .expect("the insert commits");
        inserted.push(first_time);
    }

    assert_eq!(inserted, [true, false]);
    let conn = sea_orm::Database::connect(&dsn)
        .await
        .expect("connect sqlite");
    let rows = conn
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT report_id, tenant_id, owner_id, travel_cents, meals_cents, total_cents, \
             handled_by, completed_at FROM reports"
                .to_owned(),
        ))
        .await
        .expect("read reports");
    let rows: Vec<StoredReport> = rows
        .iter()
        .map(|row| {
            (
                row.try_get("", "report_id").expect("report_id"),
                row.try_get("", "tenant_id").expect("tenant_id"),
                row.try_get("", "owner_id").expect("owner_id"),
                row.try_get("", "travel_cents").expect("travel_cents"),
                row.try_get("", "meals_cents").expect("meals_cents"),
                row.try_get("", "total_cents").expect("total_cents"),
                row.try_get("", "handled_by").expect("handled_by"),
                row.try_get("", "completed_at").expect("completed_at"),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [(
            REPORT,
            TENANT,
            OWNER,
            12_000,
            3_500,
            15_500,
            "reports-worker-0".to_owned(),
            completed_at(),
        )]
    );
}

/// Four reports of one owner in [`TENANT`]: D completed last with the lowest
/// id, A and B at one instant before it, A with the higher id, and C first
/// with the highest id.
const D: Uuid = uuid!("f5300000-0000-4000-8000-000000000001");
const B: Uuid = uuid!("f5300000-0000-4000-8000-000000000002");
const A: Uuid = uuid!("f5300000-0000-4000-8000-000000000003");
const C: Uuid = uuid!("f5300000-0000-4000-8000-000000000004");

/// When C, then A and B, then D were completed.
const T0: &str = "2026-12-02T10:30:00Z";
const T1: &str = "2026-12-02T10:31:00Z";
const T2: &str = "2026-12-02T10:32:00Z";

/// A `SQLite` file in `dir` the gear's migrations created.
async fn migrated(dir: &TempDir) -> toolkit_db::Db {
    let dsn = format!(
        "{}?mode=rwc",
        toolkit_db::sqlite_file_dsn(&dir.path().join("reports.db"))
            .expect("SQLite test path is UTF-8")
    );
    let db = toolkit_db::connect_db(&dsn, toolkit_db::ConnectOpts::default())
        .await
        .expect("connect sqlite");
    run_migrations_for_testing(&db, ReportsGear::default().migrations())
        .await
        .expect("the gear's migrations apply");
    db
}

/// Stores `reports` in one transaction.
async fn store(db: &toolkit_db::Db, reports: Vec<NewReport>) {
    db.transaction_ref(|tx| {
        Box::pin(async move {
            for report in reports {
                report
                    .insert_if_absent(tx)
                    .await
                    .map_err(|error| toolkit_db::DbError::Other(anyhow::anyhow!(error)))?;
            }
            Ok(())
        })
    })
    .await
    .expect("the inserts commit");
}

/// The report `report_id` of `owner` in `tenant`, completed at `at`.
fn new_report(report_id: Uuid, tenant_id: Uuid, owner_id: Uuid, at: &str) -> NewReport {
    NewReport {
        report_id,
        tenant_id,
        owner_id,
        travel_cents: 12_000,
        meals_cents: 3_500,
        total_cents: 15_500,
        handled_by: replica(),
        completed_at: at.parse().expect("an RFC 3339 instant"),
    }
}

/// The stored row of [`new_report`] for `report_id` of [`OWNER`] in
/// [`TENANT`], completed at `at`.
fn stored(report_id: Uuid, at: &str) -> report_row::Model {
    report_row::Model {
        report_id,
        tenant_id: TENANT,
        owner_id: OWNER,
        travel_cents: 12_000,
        meals_cents: 3_500,
        total_cents: 15_500,
        handled_by: "reports-worker-0".to_owned(),
        completed_at: at.parse().expect("an RFC 3339 instant"),
    }
}

/// A list of one report a page, each page read from the position of the
/// first row the read before returned, goes D, A, B, C: A and B, completed at
/// one instant, are ordered by id, and no page repeats or skips a report.
/// Each read returns one row more than the page holds.
#[tokio::test]
async fn a_page_breaks_a_tie_on_completed_at_by_report_id() {
    let dir = TempDir::new().expect("a temp dir");
    let db = migrated(&dir).await;
    store(
        &db,
        vec![
            new_report(D, TENANT, OWNER, T2),
            new_report(A, TENANT, OWNER, T1),
            new_report(B, TENANT, OWNER, T1),
            new_report(C, TENANT, OWNER, T0),
        ],
    )
    .await;
    let conn = db.conn().expect("a connection");
    let scope = AccessScope::for_tenant(TENANT);

    let mut page = ReportPage::newest(1).expect("a page of one");
    let mut reads = Vec::new();
    for _ in 0..5 {
        let rows = report_row::Entity::list_in_scope(&conn, &scope, page)
            .await
            .expect("list the page");
        if let Some(first) = rows.first() {
            let position = ReportCursor::from(&Report::from(first.clone()));
            page = ReportPage::before(1, position).expect("a page of one");
        }
        reads.push(rows);
    }

    assert_eq!(
        reads,
        [
            vec![stored(D, T2), stored(A, T1)],
            vec![stored(A, T1), stored(B, T1)],
            vec![stored(B, T1), stored(C, T0)],
            vec![stored(C, T0)],
            vec![],
        ]
    );
}

/// Another user of [`TENANT`].
const OTHER_OWNER: Uuid = uuid!("11000000-0000-4000-8000-000000000002");
/// Another tenant.
const OTHER_TENANT: Uuid = uuid!("b0000000-0000-4000-8000-000000000002");
/// A user of [`OTHER_TENANT`].
const OTHER_TENANT_OWNER: Uuid = uuid!("11000000-0000-4000-8000-000000000003");

/// Two reports of two users in [`TENANT`] and one in another tenant: the
/// count of [`TENANT`] is 2, under a scope of [`TENANT`] and under a scope
/// that admits every row alike, since the count is bounded to the tenant it
/// is given whatever the scope names.
#[tokio::test]
async fn the_count_holds_only_the_tenants_rows() {
    let dir = TempDir::new().expect("a temp dir");
    let db = migrated(&dir).await;
    store(
        &db,
        vec![
            new_report(A, TENANT, OWNER, T1),
            new_report(B, TENANT, OTHER_OWNER, T1),
            new_report(C, OTHER_TENANT, OTHER_TENANT_OWNER, T0),
        ],
    )
    .await;
    let conn = db.conn().expect("a connection");

    let mut counts = Vec::new();
    for scope in [AccessScope::for_tenant(TENANT), AccessScope::allow_all()] {
        counts.push(
            report_row::Entity::count_in_scope(&conn, &scope, TENANT)
                .await
                .expect("count the tenant's rows"),
        );
    }

    assert_eq!(counts, [2, 2]);
}

/// [`REPORT`] inserted for [`TENANT`], for [`OTHER_TENANT`], then for
/// [`TENANT`] again: each tenant has its own row, and the repeated insert
/// changes neither.
#[tokio::test]
async fn one_report_id_is_stored_once_in_each_tenant() {
    let dir = TempDir::new().expect("a temp dir");
    let db = migrated(&dir).await;

    let mut inserted = Vec::new();
    for report in [
        new_report(REPORT, TENANT, OWNER, T1),
        new_report(REPORT, OTHER_TENANT, OTHER_TENANT_OWNER, T0),
        new_report(REPORT, TENANT, OWNER, T2),
    ] {
        let first_time = db
            .transaction_ref(|tx| {
                Box::pin(async move {
                    report
                        .insert_if_absent(tx)
                        .await
                        .map_err(|error| toolkit_db::DbError::Other(anyhow::anyhow!(error)))
                })
            })
            .await
            .expect("the insert commits");
        inserted.push(first_time);
    }

    assert_eq!(inserted, [true, true, false]);
    let conn = db.conn().expect("a connection");
    let page = ReportPage::newest(10).expect("a page of ten");
    let rows = report_row::Entity::list_in_scope(&conn, &AccessScope::allow_all(), page)
        .await
        .expect("list every row");
    assert_eq!(
        rows,
        [
            report_row::Model {
                report_id: REPORT,
                tenant_id: TENANT,
                owner_id: OWNER,
                travel_cents: 12_000,
                meals_cents: 3_500,
                total_cents: 15_500,
                handled_by: "reports-worker-0".to_owned(),
                completed_at: T1.parse().expect("an RFC 3339 instant"),
            },
            report_row::Model {
                report_id: REPORT,
                tenant_id: OTHER_TENANT,
                owner_id: OTHER_TENANT_OWNER,
                travel_cents: 12_000,
                meals_cents: 3_500,
                total_cents: 15_500,
                handled_by: "reports-worker-0".to_owned(),
                completed_at: T0.parse().expect("an RFC 3339 instant"),
            },
        ]
    );
}

/// Two tenants store [`REPORT`], and the first one stored another report
/// before it. The scope admits every row, so only the tenant and the id given
/// to the read decide which row it returns.
#[tokio::test]
async fn a_read_by_id_returns_the_row_of_its_tenant() {
    let dir = TempDir::new().expect("a temp dir");
    let db = migrated(&dir).await;
    store(
        &db,
        vec![
            new_report(A, TENANT, OWNER, T2),
            new_report(REPORT, TENANT, OWNER, T1),
            new_report(REPORT, OTHER_TENANT, OTHER_TENANT_OWNER, T0),
        ],
    )
    .await;
    let conn = db.conn().expect("a connection");

    let mut rows = Vec::new();
    for tenant in [TENANT, OTHER_TENANT] {
        rows.push(
            report_row::Entity::get_in_scope(&conn, &AccessScope::allow_all(), tenant, REPORT)
                .await
                .expect("read the report"),
        );
    }

    assert_eq!(
        rows,
        [
            Some(report_row::Model {
                report_id: REPORT,
                tenant_id: TENANT,
                owner_id: OWNER,
                travel_cents: 12_000,
                meals_cents: 3_500,
                total_cents: 15_500,
                handled_by: "reports-worker-0".to_owned(),
                completed_at: T1.parse().expect("an RFC 3339 instant"),
            }),
            Some(report_row::Model {
                report_id: REPORT,
                tenant_id: OTHER_TENANT,
                owner_id: OTHER_TENANT_OWNER,
                travel_cents: 12_000,
                meals_cents: 3_500,
                total_cents: 15_500,
                handled_by: "reports-worker-0".to_owned(),
                completed_at: T0.parse().expect("an RFC 3339 instant"),
            }),
        ]
    );
}
