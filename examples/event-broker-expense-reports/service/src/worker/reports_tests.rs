//! A report computed from a request, and its row inserted once into a
//! `SQLite` file the gear's migrations created.

use sea_orm::entity::prelude::DateTimeUtc;
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use tempfile::TempDir;
use toolkit::contracts::DatabaseCapability;
use toolkit_db::migration_runner::run_migrations_for_testing;
use uuid::{Uuid, uuid};

use event_broker_expense_reports_events::ReportRequestedV1;

use super::{NewReport, ReportOf};
use crate::ReportsGear;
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
        "sqlite://{}?mode=rwc",
        dir.path().join("reports.db").to_string_lossy()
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
