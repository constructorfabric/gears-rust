//! The reports database as the runtime migrates it: the gear's migrations run
//! on a fresh `SQLite` file through the toolkit's migration runner, then the
//! catalog is read through connections the fixture opens itself.

use sea_orm_migration::sea_orm::sqlx::error::ErrorKind;
use sea_orm_migration::sea_orm::{
    self, ConnectionTrait, DatabaseConnection, DbBackend, DbErr, RuntimeErr, Statement, Value,
};
use tempfile::TempDir;
use toolkit::contracts::DatabaseCapability;
use toolkit_db::migration_runner::{MigrationResult, run_migrations_for_testing};
use uuid::{Uuid, uuid};

use crate::ReportsGear;

/// The runner's history table for `run_migrations_for_testing`, which runs
/// under the gear name `_test`.
const HISTORY_TABLE: &str = "toolkit_migrations___test__f3747cc1";

const REPORT_A: Uuid = uuid!("a0000000-0000-4000-8000-0000000000a1");
const REPORT_B: Uuid = uuid!("a0000000-0000-4000-8000-0000000000a2");
const REPORT_C: Uuid = uuid!("a0000000-0000-4000-8000-0000000000a3");
const REPORT_REFUSED: Uuid = uuid!("a0000000-0000-4000-8000-0000000000ff");
const TENANT: Uuid = uuid!("b0000000-0000-4000-8000-000000000001");
const OTHER_TENANT: Uuid = uuid!("b0000000-0000-4000-8000-000000000002");
const OWNER: Uuid = uuid!("c0000000-0000-4000-8000-000000000001");
const COMPLETED_AT: &str = "2026-12-02T10:30:00+00:00";

/// A fresh `SQLite` file in its own directory, removed with the directory.
struct ScratchDatabase {
    _dir: TempDir,
    dsn: String,
    db: toolkit_db::Db,
}

impl ScratchDatabase {
    async fn create() -> Self {
        let dir = tempfile::tempdir().expect("a temp dir");
        let dsn = format!(
            "{}?mode=rwc",
            toolkit_db::sqlite_file_dsn(&dir.path().join("reports.db"))
                .expect("SQLite test path is UTF-8")
        );
        let db = toolkit_db::connect_db(&dsn, toolkit_db::ConnectOpts::default())
            .await
            .expect("connect sqlite");
        Self { _dir: dir, dsn, db }
    }

    async fn migrate(&self) -> MigrationResult {
        run_migrations_for_testing(&self.db, ReportsGear::default().migrations())
            .await
            .expect("the gear's migrations apply")
    }

    async fn connect(&self) -> DatabaseConnection {
        sea_orm::Database::connect(&self.dsn)
            .await
            .expect("connect sqlite")
    }

    async fn rows(&self, sql: &str) -> Vec<sea_orm::QueryResult> {
        let conn = self.connect().await;
        conn.query_all_raw(Statement::from_string(DbBackend::Sqlite, sql.to_owned()))
            .await
            .unwrap_or_else(|err| panic!("{sql}: {err}"))
    }

    /// `(name, notnull, pk)` of every column of `table`, in declaration order.
    async fn table_info(&self, table: &str) -> Vec<(String, bool, i64)> {
        self.rows(&format!("PRAGMA table_info({table})"))
            .await
            .into_iter()
            .map(|row| {
                (
                    row.try_get::<String>("", "name").expect("name"),
                    row.try_get::<i64>("", "notnull").expect("notnull") == 1,
                    row.try_get::<i64>("", "pk").expect("pk"),
                )
            })
            .collect()
    }

    /// `(column, descending)` of every key column of index `name`, in key order.
    async fn index_keys(&self, name: &str) -> Vec<(String, bool)> {
        self.rows(&format!("PRAGMA index_xinfo({name})"))
            .await
            .into_iter()
            .filter(|row| row.try_get::<i64>("", "key").expect("key") == 1)
            .map(|row| {
                (
                    row.try_get::<String>("", "name").expect("name"),
                    row.try_get::<i64>("", "desc").expect("desc") == 1,
                )
            })
            .collect()
    }

    /// The applied migration names in the runner's history, in the order applied.
    async fn history(&self) -> Vec<String> {
        self.rows(&format!(
            "SELECT version FROM \"{HISTORY_TABLE}\" ORDER BY rowid"
        ))
        .await
        .into_iter()
        .map(|row| row.try_get::<String>("", "version").expect("version"))
        .collect()
    }
}

fn owned(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

#[derive(Debug, PartialEq)]
struct StoredReport {
    report_id: Uuid,
    tenant_id: Uuid,
    owner_id: Uuid,
    travel_cents: i64,
    meals_cents: i64,
    total_cents: i64,
    handled_by: String,
    completed_at: sea_orm::prelude::DateTimeWithTimeZone,
}

impl StoredReport {
    /// A valid report: 120.00 travel and 34.50 meals.
    fn valid(report_id: Uuid) -> Self {
        Self {
            report_id,
            tenant_id: TENANT,
            owner_id: OWNER,
            travel_cents: 12_000,
            meals_cents: 3_450,
            total_cents: 15_450,
            handled_by: "reports-worker-5d8f7c9b4-x2kqp".to_owned(),
            completed_at: sea_orm::prelude::DateTimeWithTimeZone::parse_from_rfc3339(COMPLETED_AT)
                .expect("a fixed timestamp"),
        }
    }

    async fn insert(&self, conn: &DatabaseConnection) -> Result<(), DbErr> {
        let values: [Value; 8] = [
            self.report_id.into(),
            self.tenant_id.into(),
            self.owner_id.into(),
            self.travel_cents.into(),
            self.meals_cents.into(),
            self.total_cents.into(),
            self.handled_by.clone().into(),
            self.completed_at.into(),
        ];
        conn.execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "INSERT INTO reports (report_id, tenant_id, owner_id, travel_cents, meals_cents, \
             total_cents, handled_by, completed_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            values,
        ))
        .await
        .map(|_| ())
    }

    async fn read_all(database: &ScratchDatabase) -> Vec<Self> {
        database
            .rows("SELECT * FROM reports ORDER BY report_id, tenant_id")
            .await
            .into_iter()
            .map(|row| Self {
                report_id: row.try_get("", "report_id").expect("report_id"),
                tenant_id: row.try_get("", "tenant_id").expect("tenant_id"),
                owner_id: row.try_get("", "owner_id").expect("owner_id"),
                travel_cents: row.try_get("", "travel_cents").expect("travel_cents"),
                meals_cents: row.try_get("", "meals_cents").expect("meals_cents"),
                total_cents: row.try_get("", "total_cents").expect("total_cents"),
                handled_by: row.try_get("", "handled_by").expect("handled_by"),
                completed_at: row.try_get("", "completed_at").expect("completed_at"),
            })
            .collect()
    }
}

/// The constraint kind the driver reports for a refused write; any other
/// error fails the test.
fn violation(err: &DbErr) -> ErrorKind {
    let DbErr::Exec(RuntimeErr::SqlxError(sqlx_err)) = err else {
        panic!("expected a driver error, got {err:?}");
    };
    let sea_orm::sqlx::Error::Database(database_err) = sqlx_err.as_ref() else {
        panic!("expected a database error, got {sqlx_err:?}");
    };
    database_err.kind()
}

/// One history for both roles: the example's three migrations, the
/// unprefixed outbox and the producer registrations, sorted by name as the
/// runner applies them.
#[test]
fn the_gear_lists_every_migration_in_runner_order() {
    let mut names: Vec<String> = ReportsGear::default()
        .migrations()
        .iter()
        .map(|migration| migration.name().to_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        owned(&[
            "m001_create_event_broker_producer_registrations",
            "m001_create_toolkit_outbox_schema",
            "m002_toolkit_outbox_metrics_indexes",
            "m20261202_000001_reports",
            "m20261202_000002_worker_consumer_group",
            "m20261202_000003_consumer_offsets",
        ])
    );
}

/// Every table and index of the reports database exists after one run, with
/// the key and nullability of each column of the gear's own tables, and the
/// owner index sorted newest first.
#[tokio::test]
async fn migrating_creates_every_table_of_the_reports_database() {
    let database = ScratchDatabase::create().await;
    database.migrate().await;

    let catalog: Vec<(String, String)> = database
        .rows(&format!(
            "SELECT type, name FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' \
             AND name <> '{HISTORY_TABLE}' ORDER BY type, name"
        ))
        .await
        .into_iter()
        .map(|row| {
            (
                row.try_get::<String>("", "type").expect("type"),
                row.try_get::<String>("", "name").expect("name"),
            )
        })
        .collect();
    let entry = |kind: &str, name: &str| (kind.to_owned(), name.to_owned());
    assert_eq!(
        catalog,
        vec![
            entry("index", "idx_toolkit_outbox_dl_open"),
            entry("index", "idx_toolkit_outbox_dl_status_deadline"),
            entry("index", "idx_toolkit_outbox_dl_status_failed"),
            entry("index", "idx_toolkit_outbox_incoming_body_id"),
            entry("index", "idx_toolkit_outbox_incoming_partition"),
            entry("index", "idx_toolkit_outbox_outgoing_body_id"),
            entry("index", "idx_toolkit_outbox_outgoing_partition_seq"),
            entry("index", "idx_toolkit_outbox_trace_key"),
            entry("index", "idx_toolkit_outbox_trace_mail"),
            entry("index", "idx_toolkit_outbox_trace_retrying"),
            entry("index", "reports_owner_recent"),
            entry("index", "reports_tenant"),
            entry("table", "evbk_consumer_offsets"),
            entry("table", "event_broker_producer_registrations"),
            entry("table", "reports"),
            entry("table", "toolkit_outbox_body"),
            entry("table", "toolkit_outbox_dead_letters"),
            entry("table", "toolkit_outbox_incoming"),
            entry("table", "toolkit_outbox_outgoing"),
            entry("table", "toolkit_outbox_partitions"),
            entry("table", "toolkit_outbox_processor"),
            entry("table", "toolkit_outbox_trace"),
            entry("table", "toolkit_outbox_vacuum_counter"),
            entry("table", "worker_consumer_group"),
        ]
    );

    let column = |name: &str, notnull: bool, pk: i64| (name.to_owned(), notnull, pk);
    assert_eq!(
        database.table_info("reports").await,
        vec![
            column("report_id", true, 2),
            column("tenant_id", true, 1),
            column("owner_id", true, 0),
            column("travel_cents", true, 0),
            column("meals_cents", true, 0),
            column("total_cents", true, 0),
            column("handled_by", true, 0),
            column("completed_at", true, 0),
        ]
    );
    assert_eq!(
        database.table_info("worker_consumer_group").await,
        vec![column("tenant_id", true, 1), column("group_id", true, 0)]
    );
    assert_eq!(
        database.table_info("evbk_consumer_offsets").await,
        vec![
            column("consumer_group_id", true, 1),
            column("topic", true, 2),
            column("partition", true, 3),
            column("offset", true, 0),
            column("updated_at", true, 0),
        ]
    );

    let key = |name: &str, descending: bool| (name.to_owned(), descending);
    assert_eq!(
        database.index_keys("reports_tenant").await,
        vec![key("tenant_id", false)]
    );
    assert_eq!(
        database.index_keys("reports_owner_recent").await,
        vec![
            key("tenant_id", false),
            key("owner_id", false),
            key("completed_at", true),
            key("report_id", true),
        ]
    );
}

/// Amounts are 1 to 1,000,000 cents each and the total is their sum; a
/// report id is stored once in its tenant, and another tenant stores the same
/// id. Each refused write leaves the table as it was.
#[tokio::test]
async fn the_report_checks_refuse_bad_amounts() {
    let database = ScratchDatabase::create().await;
    database.migrate().await;
    let conn = database.connect().await;

    StoredReport::valid(REPORT_A)
        .insert(&conn)
        .await
        .expect("a valid report is stored");
    assert_eq!(
        StoredReport::read_all(&database).await,
        vec![StoredReport::valid(REPORT_A)]
    );

    // Each refused report breaks one rule only: the other amounts are in
    // range and the total is their sum.
    let refused = [
        (
            StoredReport {
                travel_cents: 0,
                total_cents: 3_450,
                ..StoredReport::valid(REPORT_REFUSED)
            },
            ErrorKind::CheckViolation,
        ),
        (
            StoredReport {
                travel_cents: 1_000_001,
                total_cents: 1_003_451,
                ..StoredReport::valid(REPORT_REFUSED)
            },
            ErrorKind::CheckViolation,
        ),
        (
            StoredReport {
                meals_cents: 0,
                total_cents: 12_000,
                ..StoredReport::valid(REPORT_REFUSED)
            },
            ErrorKind::CheckViolation,
        ),
        (
            StoredReport {
                meals_cents: 1_000_001,
                total_cents: 1_012_001,
                ..StoredReport::valid(REPORT_REFUSED)
            },
            ErrorKind::CheckViolation,
        ),
        (
            StoredReport {
                total_cents: 15_451,
                ..StoredReport::valid(REPORT_REFUSED)
            },
            ErrorKind::CheckViolation,
        ),
        (StoredReport::valid(REPORT_A), ErrorKind::UniqueViolation),
    ];
    for (report, expected) in refused {
        let err = report
            .insert(&conn)
            .await
            .expect_err(&format!("{report:?} must be refused"));
        assert_eq!(violation(&err), expected, "{report:?}");
        assert_eq!(
            StoredReport::read_all(&database).await,
            vec![StoredReport::valid(REPORT_A)],
            "{report:?}"
        );
    }

    let other_tenants = StoredReport {
        tenant_id: OTHER_TENANT,
        ..StoredReport::valid(REPORT_A)
    };
    other_tenants
        .insert(&conn)
        .await
        .expect("the same id in another tenant is accepted");

    let lower = StoredReport {
        travel_cents: 1,
        meals_cents: 1,
        total_cents: 2,
        ..StoredReport::valid(REPORT_B)
    };
    let upper = StoredReport {
        travel_cents: 1_000_000,
        meals_cents: 1_000_000,
        total_cents: 2_000_000,
        ..StoredReport::valid(REPORT_C)
    };
    lower
        .insert(&conn)
        .await
        .expect("the lower bound is accepted");
    upper
        .insert(&conn)
        .await
        .expect("the upper bound is accepted");
    assert_eq!(
        StoredReport::read_all(&database).await,
        vec![
            StoredReport::valid(REPORT_A),
            StoredReport {
                tenant_id: OTHER_TENANT,
                ..StoredReport::valid(REPORT_A)
            },
            StoredReport {
                travel_cents: 1,
                meals_cents: 1,
                total_cents: 2,
                ..StoredReport::valid(REPORT_B)
            },
            StoredReport {
                travel_cents: 1_000_000,
                meals_cents: 1_000_000,
                total_cents: 2_000_000,
                ..StoredReport::valid(REPORT_C)
            },
        ]
    );
}

/// `migrate` is idempotent: a second run on a migrated database applies
/// nothing and leaves the history as the first run wrote it.
#[tokio::test]
async fn migrating_twice_applies_nothing_the_second_time() {
    let database = ScratchDatabase::create().await;
    let names = owned(&[
        "m001_create_event_broker_producer_registrations",
        "m001_create_toolkit_outbox_schema",
        "m002_toolkit_outbox_metrics_indexes",
        "m20261202_000001_reports",
        "m20261202_000002_worker_consumer_group",
        "m20261202_000003_consumer_offsets",
    ]);

    let first = database.migrate().await;
    assert_eq!(
        (first.applied, first.skipped, first.applied_names),
        (6, 0, names.clone())
    );
    assert_eq!(database.history().await, names);

    let second = database.migrate().await;
    assert_eq!(
        (second.applied, second.skipped, second.applied_names),
        (0, 6, Vec::<String>::new())
    );
    assert_eq!(database.history().await, names);
}
