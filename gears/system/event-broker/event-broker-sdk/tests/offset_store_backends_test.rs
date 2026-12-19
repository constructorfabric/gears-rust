//! The `LocalDbOffsetManager` table on every engine its DDL runs on: the DDL
//! applies to an empty database and runs again over the existing table, a
//! committed offset loads back as an exact position, its row reads back with
//! every column (`updated_at` as UTC), a second commit to the same key updates
//! that one row, and another partition stays at the fallback.
//!
//! `PostgreSQL` runs on `libs/test-containers`' pinned tag, or on the server
//! `EB_TEST_POSTGRES_URL` names, in a database of its own. Without Docker the
//! `PostgreSQL` test is skipped with the reason printed;
//! `EB_TEST_REQUIRE_DOCKER=1` (the `eb-sdk-db` make lane, CI) makes that a
//! failure instead.
//!
//! ```text
//! cargo test -p cf-gears-event-broker-sdk --features db,integration \
//!     --test offset_store_backends_test
//! ```
//!
//! Append `-- _on_sqlite` for a run without Docker.

#![cfg(all(feature = "db", feature = "integration"))]

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use event_broker_sdk::consumer::{
    CommitOffsetInTx, Fallback, LOCAL_DB_OFFSET_STORE_MIGRATION_SQL, LocalDbOffsetManager,
    OffsetStore, Position,
};
use event_broker_sdk::{ConsumerGroupId, GtsInstanceId, Sequence};
use sea_orm::{ConnectionTrait, Database, DatabaseConnection, Statement};
use testcontainers::ImageExt;
use testcontainers::runners::AsyncRunner;
use toolkit_gts::gts_id;
use uuid::Uuid;

/// Bounds every database await; each one takes milliseconds when healthy.
const BOUND: Duration = Duration::from_secs(30);

/// Bounds the container start, which includes pulling the image on a cold
/// cache.
const START_BOUND: Duration = Duration::from_secs(300);

const TOPIC: &str = gts_id!("gts.cf.test.events.topic.v1~cf.test.events.orders.v1");

const ROW_QUERY: &str = "SELECT consumer_group_id, topic, partition, \"offset\", updated_at \
                         FROM evbk_consumer_offsets";

#[derive(Debug, Clone, Copy)]
enum Engine {
    Sqlite,
    Postgres,
}

/// A database no other test uses, kept alive (with its server) for as long as
/// this value lives.
struct OffsetsDb {
    /// What both the raw connection and `toolkit_db` open.
    dsn: String,
    /// The `PostgreSQL` container, stopped when dropped; `None` on `SQLite` or
    /// an external server.
    _container: Option<Box<dyn Send>>,
}

impl OffsetsDb {
    /// `None` (after printing why) when the engine's container cannot start
    /// and Docker is not required; a panic when it is.
    async fn open(engine: Engine) -> Option<Self> {
        match engine {
            // A named shared-cache memory database lives while one connection
            // to it is open; the test's raw connection keeps it.
            Engine::Sqlite => Some(Self {
                dsn: format!(
                    "sqlite:file:sdk_offsets_{}?mode=memory&cache=shared",
                    Self::short_id()
                ),
                _container: None,
            }),
            Engine::Postgres => Self::open_postgres().await,
        }
    }

    async fn open_postgres() -> Option<Self> {
        let (server_url, container) = match std::env::var("EB_TEST_POSTGRES_URL") {
            Ok(url) => (url, None),
            Err(_) => {
                let started = tokio::time::timeout(
                    START_BOUND,
                    test_containers::postgres()
                        .with_container_name(format!("eb-sdk-offsets-{}", Self::short_id()))
                        .start(),
                )
                .await
                .unwrap_or_else(|_| {
                    panic!("the postgres container did not start within {START_BOUND:?}")
                });
                let container = match started {
                    Ok(container) => container,
                    Err(err) => {
                        assert!(
                            !Self::require_docker(),
                            "EB_TEST_REQUIRE_DOCKER=1 but postgres did not start: {err}"
                        );
                        eprintln!(
                            "skipped: the postgres container did not start (no Docker?): {err}"
                        );
                        return None;
                    }
                };
                let port = within_bound("the mapped port", container.get_host_port_ipv4(5432))
                    .await
                    .expect("mapped port");
                let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
                (url, Some(Box::new(container) as Box<dyn Send>))
            }
        };

        let database = format!("sdk_offsets_{}", Self::short_id());
        let admin = within_bound("the admin connect", Database::connect(&server_url))
            .await
            .expect("connect to the postgres server");
        within_bound(
            "CREATE DATABASE",
            admin.execute_unprepared(&format!("CREATE DATABASE {database}")),
        )
        .await
        .expect("create the test database");
        within_bound("the admin close", admin.close())
            .await
            .expect("close the admin connection");

        Some(Self {
            dsn: Self::database_url(&server_url, &database),
            _container: container,
        })
    }

    /// Whether a missing Docker fails the run rather than skipping the test.
    fn require_docker() -> bool {
        std::env::var_os("EB_TEST_REQUIRE_DOCKER").is_some_and(|v| v != "0" && !v.is_empty())
    }

    /// Six hex digits of a v4 UUID, so names of concurrent runs do not collide.
    fn short_id() -> String {
        Uuid::new_v4().simple().to_string()[..6].to_owned()
    }

    /// `server_url` with its database path replaced by `database`, its query
    /// kept.
    fn database_url(server_url: &str, database: &str) -> String {
        let (base, query) = server_url
            .split_once('?')
            .map_or((server_url, None), |(base, query)| (base, Some(query)));
        let authority = base.find("://").map_or(0, |at| at + 3);
        let root = base[authority..]
            .find('/')
            .map_or(base, |slash| &base[..authority + slash]);
        match query {
            Some(query) => format!("{root}/{database}?{query}"),
            None => format!("{root}/{database}"),
        }
    }
}

async fn within_bound<F: Future>(what: &str, future: F) -> F::Output {
    tokio::time::timeout(BOUND, future)
        .await
        .unwrap_or_else(|_| panic!("{what} did not finish within {BOUND:?}"))
}

/// Every row of the table: its key and offset, then `updated_at` as UTC.
async fn read_rows(raw: &DatabaseConnection) -> Vec<((Uuid, String, i32, i64), DateTime<Utc>)> {
    let rows = within_bound(
        "the row read",
        raw.query_all_raw(Statement::from_string(
            raw.get_database_backend(),
            ROW_QUERY.to_owned(),
        )),
    )
    .await
    .expect("read the offset rows");
    rows.iter()
        .map(|row| {
            (
                (
                    row.try_get("", "consumer_group_id")
                        .expect("consumer_group_id"),
                    row.try_get("", "topic").expect("topic"),
                    row.try_get("", "partition").expect("partition"),
                    row.try_get("", "offset").expect("offset"),
                ),
                row.try_get("", "updated_at").expect("updated_at as UTC"),
            )
        })
        .collect()
}

/// Commits `offset` for `group`, `topic` and partition 3 in one transaction.
async fn commit(
    db: &toolkit_db::Db,
    manager: &Arc<LocalDbOffsetManager>,
    group: ConsumerGroupId,
    topic: &GtsInstanceId,
    offset: Sequence,
) {
    let (tx_manager, tx_topic) = (Arc::clone(manager), topic.clone());
    within_bound(
        "the commit transaction",
        db.transaction_ref(move |tx| {
            Box::pin(async move {
                tx_manager
                    .commit_in_tx(tx, &group, &tx_topic, 3, offset)
                    .await
                    .map_err(|err| toolkit_db::DbError::InvalidConfig(err.to_string()))?;
                Ok(())
            })
        }),
    )
    .await
    .expect("commit the offset");
}

/// The commit window around `commit`, widened to whole microseconds:
/// `PostgreSQL` keeps microseconds, and a stamp inside `[before, after]` stays
/// inside `[floor(before), floor(after) + 1us]` however it is rounded.
fn micros_window(before: DateTime<Utc>, after: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>) {
    let micro = TimeDelta::microseconds(1);
    (
        before
            .duration_trunc(micro)
            .expect("truncate to microseconds"),
        after
            .duration_trunc(micro)
            .expect("truncate to microseconds")
            + micro,
    )
}

async fn a_committed_offset_round_trips(engine: Engine) {
    let Some(offsets_db) = OffsetsDb::open(engine).await else {
        return;
    };
    let raw = within_bound("the raw connect", Database::connect(&offsets_db.dsn))
        .await
        .expect("raw connect");

    // `CREATE TABLE IF NOT EXISTS`: a second run over the existing table succeeds.
    for run in ["first", "second"] {
        within_bound(
            "the DDL",
            raw.execute_raw(Statement::from_string(
                raw.get_database_backend(),
                LOCAL_DB_OFFSET_STORE_MIGRATION_SQL.to_owned(),
            )),
        )
        .await
        .unwrap_or_else(|err| panic!("{run} DDL run: {err}"));
    }

    let db = within_bound(
        "the toolkit_db connect",
        toolkit_db::connect_db(
            &offsets_db.dsn,
            toolkit_db::ConnectOpts {
                max_conns: Some(1),
                ..toolkit_db::ConnectOpts::default()
            },
        ),
    )
    .await
    .expect("toolkit_db connect");
    let manager = Arc::new(LocalDbOffsetManager::new(db.clone(), Fallback::Earliest));
    let group = ConsumerGroupId::new(Uuid::from_u128(1));
    let orders = GtsInstanceId::try_new(TOPIC).expect("valid GTS instance id");

    // `commit_in_tx` stamps `updated_at` with `Utc::now()` itself and takes no
    // clock, so a window read around the commit is the only possible assert.
    let before = Utc::now();
    commit(&db, &manager, group, &orders, Sequence::assigned(99)).await;
    let (from, to) = micros_window(before, Utc::now());

    assert_eq!(
        within_bound("the load", manager.load_position(&group, &orders, 3))
            .await
            .expect("load the committed position"),
        Position::Exact(Sequence::assigned(99))
    );
    let rows = read_rows(&raw).await;
    let [(stored, updated_at)] = rows.as_slice() else {
        panic!("expected exactly one offset row, got {rows:?}");
    };
    assert_eq!(
        stored,
        &(Uuid::from_u128(1), TOPIC.to_owned(), 3, 99),
        "the committed row"
    );
    assert!(
        from <= *updated_at && *updated_at <= to,
        "updated_at {updated_at} outside the commit window [{from}, {to}]"
    );

    // The same key again: the upsert's conflict path updates the one row.
    let before = Utc::now();
    commit(&db, &manager, group, &orders, Sequence::assigned(100)).await;
    let (from, to) = micros_window(before, Utc::now());

    assert_eq!(
        within_bound("the load", manager.load_position(&group, &orders, 3))
            .await
            .expect("load the recommitted position"),
        Position::Exact(Sequence::assigned(100))
    );
    let rows = read_rows(&raw).await;
    let [(stored, updated_at)] = rows.as_slice() else {
        panic!("expected exactly one offset row after the second commit, got {rows:?}");
    };
    assert_eq!(
        stored,
        &(Uuid::from_u128(1), TOPIC.to_owned(), 3, 100),
        "the recommitted row"
    );
    assert!(
        from <= *updated_at && *updated_at <= to,
        "updated_at {updated_at} outside the second commit window [{from}, {to}]"
    );

    assert_eq!(
        within_bound("the load", manager.load_position(&group, &orders, 4))
            .await
            .expect("load an uncommitted partition"),
        Position::Earliest
    );
}

/// A table created with the previous DDL, column `offset`, still round-trips:
/// the store reads and writes exactly that column.
#[tokio::test]
async fn a_table_created_with_the_previous_ddl_round_trips() {
    let Some(offsets_db) = OffsetsDb::open(Engine::Sqlite).await else {
        return;
    };
    let raw = within_bound("the raw connect", Database::connect(&offsets_db.dsn))
        .await
        .expect("raw connect");

    // The DDL an existing database's `evbk_consumer_offsets` table was created
    // with, verbatim except the column: `offset`.
    const PREVIOUS_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS evbk_consumer_offsets (
    consumer_group_id UUID NOT NULL,
    topic VARCHAR(1024) NOT NULL,
    partition INTEGER NOT NULL,
    offset BIGINT NOT NULL,
    updated_at TIMESTAMP WITH TIME ZONE NOT NULL,
    PRIMARY KEY (consumer_group_id, topic, partition)
);
"#;
    within_bound(
        "the previous DDL",
        raw.execute_raw(Statement::from_string(
            raw.get_database_backend(),
            PREVIOUS_DDL.to_owned(),
        )),
    )
    .await
    .expect("create the table with the previous DDL");

    let db = within_bound(
        "the toolkit_db connect",
        toolkit_db::connect_db(
            &offsets_db.dsn,
            toolkit_db::ConnectOpts {
                max_conns: Some(1),
                ..toolkit_db::ConnectOpts::default()
            },
        ),
    )
    .await
    .expect("toolkit_db connect");
    let manager = Arc::new(LocalDbOffsetManager::new(db.clone(), Fallback::Earliest));
    let group = ConsumerGroupId::new(Uuid::from_u128(1));
    let orders = GtsInstanceId::try_new(TOPIC).expect("valid GTS instance id");

    // The commit maps the store error with `Debug`, whose `detail` names the
    // column the engine refused on a failed commit.
    let tx_manager = Arc::clone(&manager);
    let tx_orders = orders.clone();
    let before = Utc::now();
    within_bound(
        "the commit transaction",
        db.transaction_ref(move |tx| {
            Box::pin(async move {
                tx_manager
                    .commit_in_tx(tx, &group, &tx_orders, 3, Sequence::assigned(99))
                    .await
                    .map_err(|err| toolkit_db::DbError::InvalidConfig(format!("{err:?}")))?;
                Ok(())
            })
        }),
    )
    .await
    .expect("commit the offset");
    let (from, to) = micros_window(before, Utc::now());

    assert_eq!(
        within_bound("the load", manager.load_position(&group, &orders, 3))
            .await
            .expect("load the committed position"),
        Position::Exact(Sequence::assigned(99))
    );

    let rows = within_bound(
        "the row read",
        raw.query_all_raw(Statement::from_string(
            raw.get_database_backend(),
            "SELECT consumer_group_id, topic, partition, offset, updated_at \
             FROM evbk_consumer_offsets"
                .to_owned(),
        )),
    )
    .await
    .expect("read the offset row");
    let [row] = rows.as_slice() else {
        panic!("expected exactly one offset row, got {rows:?}");
    };
    let stored: (Uuid, String, i32, i64) = (
        row.try_get("", "consumer_group_id")
            .expect("consumer_group_id"),
        row.try_get("", "topic").expect("topic"),
        row.try_get("", "partition").expect("partition"),
        row.try_get("", "offset").expect("offset"),
    );
    assert_eq!(
        stored,
        (Uuid::from_u128(1), TOPIC.to_owned(), 3, 99),
        "the committed row"
    );
    let updated_at: DateTime<Utc> = row.try_get("", "updated_at").expect("updated_at as UTC");
    assert!(
        from <= updated_at && updated_at <= to,
        "updated_at {updated_at} outside the commit window [{from}, {to}]"
    );
}

#[tokio::test]
async fn a_committed_offset_round_trips_on_sqlite() {
    a_committed_offset_round_trips(Engine::Sqlite).await;
}

#[tokio::test]
async fn a_committed_offset_round_trips_on_postgres() {
    a_committed_offset_round_trips(Engine::Postgres).await;
}

/// The DDL applies verbatim on `PostgreSQL`, where `offset` is a reserved word:
/// both `CREATE TABLE IF NOT EXISTS` runs succeed, and a read naming every
/// column the DDL declares succeeds over the empty table.
#[tokio::test]
async fn the_offset_store_ddl_applies_on_postgres() {
    let Some(offsets_db) = OffsetsDb::open(Engine::Postgres).await else {
        return;
    };
    let raw = within_bound("the raw connect", Database::connect(&offsets_db.dsn))
        .await
        .expect("raw connect");

    // `CREATE TABLE IF NOT EXISTS`: a second run over the existing table succeeds.
    for run in ["first", "second"] {
        within_bound(
            "the DDL",
            raw.execute_raw(Statement::from_string(
                raw.get_database_backend(),
                LOCAL_DB_OFFSET_STORE_MIGRATION_SQL.to_owned(),
            )),
        )
        .await
        .unwrap_or_else(|err| panic!("{run} DDL run: {err}"));
    }

    // A read naming every column the DDL declares: a missing or differently
    // named column makes it fail, so `offset` is the created column's real name.
    let rows = within_bound(
        "the column read",
        raw.query_all_raw(Statement::from_string(
            raw.get_database_backend(),
            "SELECT consumer_group_id, topic, partition, \"offset\", updated_at \
             FROM evbk_consumer_offsets"
                .to_owned(),
        )),
    )
    .await
    .expect("read the empty offset table");
    assert!(
        rows.is_empty(),
        "expected no rows in the fresh table, got {rows:?}"
    );
}
