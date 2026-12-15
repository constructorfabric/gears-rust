use super::{MIGRATIONS_TRACKER, migration_names, render_ddl, tracker_ddl};
use crate::infra::storage::topology::Topology;

fn cluster(records_local: &str, catalog_local: &str) -> Topology {
    cluster_at(records_local, catalog_local, None)
}

/// [`cluster`] with the local tables under a configured Keeper path.
fn cluster_at(records_local: &str, catalog_local: &str, zoo_path: Option<&str>) -> Topology {
    Topology::Cluster {
        name: "uc".to_owned(),
        records_local: records_local.to_owned(),
        catalog_local: catalog_local.to_owned(),
        zoo_path: zoo_path.map(str::to_owned),
        insert_quorum: None,
    }
}

// ── Step list ────────────────────────────────────────────────────────────────

/// Shipped steps are matched by name, so names must be unique, ordered and
/// shaped `mNNNN_snake_case`: a rename or reorder would re-run a step.
#[test]
fn migration_names_are_unique_ordered_and_well_formed() {
    let names = migration_names();
    assert!(!names.is_empty());
    for (i, name) in names.iter().enumerate() {
        let (prefix, rest) = name.split_at(5);
        assert_eq!(
            prefix,
            format!("m{:04}", i + 1),
            "step {i} must be numbered in order: {name}"
        );
        assert!(
            rest.starts_with('_')
                && rest.len() > 1
                && rest[1..]
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
            "malformed step name {name}"
        );
    }
}

#[test]
fn shipped_steps_are_pinned() {
    assert_eq!(
        migration_names(),
        ["m0001_init", "m0002_insert_dedup_window"]
    );
}

// ── Rendering ────────────────────────────────────────────────────────────────

/// `m0002_insert_dedup_window` only reconciles live state, so the rendered DDL
/// is exactly `m0001_init`'s tables: two on a single node, a local and a
/// `Distributed` table per logical table on a cluster.
#[tokio::test]
async fn render_ddl_records_only_the_create_statements() {
    let single = render_ddl(&Topology::SingleNode, 3600).await.unwrap();
    assert_eq!(single.len(), 2, "{single:#?}");
    let clustered = render_ddl(
        &cluster("usage_records_local", "usage_type_catalog_local"),
        3600,
    )
    .await
    .unwrap();
    assert_eq!(clustered.len(), 4, "{clustered:#?}");
    for stmt in single.iter().chain(&clustered) {
        assert!(stmt.starts_with("CREATE TABLE IF NOT EXISTS "), "{stmt}");
    }
}

/// A configured Keeper path lands on both local tables and nowhere else.
#[tokio::test]
async fn render_ddl_puts_the_configured_zoo_path_on_both_local_tables() {
    let topology = cluster_at(
        "usage_records_local",
        "usage_type_catalog_local",
        Some("/ch/{shard}/{database}/{table}"),
    );
    let ddl = render_ddl(&topology, 3600).await.unwrap();
    let with_path: Vec<&String> = ddl
        .iter()
        .filter(|stmt| {
            stmt.contains(
                "ReplicatedReplacingMergeTree('/ch/{shard}/{database}/{table}', '{replica}', \
                 version)",
            )
        })
        .collect();
    assert_eq!(with_path.len(), 2, "{ddl:#?}");
    assert!(
        with_path[0].starts_with("CREATE TABLE IF NOT EXISTS usage_type_catalog_local ")
            && with_path[1].starts_with("CREATE TABLE IF NOT EXISTS usage_records_local "),
        "{ddl:#?}"
    );
}

// ── Tracking table ───────────────────────────────────────────────────────────

#[test]
fn single_node_tracker_is_a_plain_replacing_merge_tree() {
    let ddl = tracker_ddl(&Topology::SingleNode);
    assert!(
        ddl.starts_with(&format!(
            "CREATE TABLE IF NOT EXISTS {MIGRATIONS_TRACKER}\n"
        )),
        "{ddl}"
    );
    assert!(
        ddl.contains("ENGINE = ReplacingMergeTree\nORDER BY (name)"),
        "{ddl}"
    );
    assert!(!ddl.contains("ON CLUSTER"), "{ddl}");
}

/// One Keeper path for the cluster and a per-host replica name, so every
/// host holds the same history.
#[test]
fn cluster_tracker_is_replicated_to_every_host() {
    let ddl = tracker_ddl(&cluster("usage_records_local", "usage_type_catalog_local"));
    assert!(
        ddl.contains(&format!("{MIGRATIONS_TRACKER} ON CLUSTER uc\n")),
        "{ddl}"
    );
    assert!(
        ddl.contains(&format!(
            "ReplicatedReplacingMergeTree('/clickhouse/tables/{{database}}/{MIGRATIONS_TRACKER}', \
             '{{shard}}_{{replica}}')"
        )),
        "{ddl}"
    );
}

/// The tracker is one history for the whole cluster, so the per-shard path
/// configured for the data tables does not apply to it.
#[test]
fn cluster_tracker_keeps_its_own_keeper_path() {
    let topology = cluster_at(
        "usage_records_local",
        "usage_type_catalog_local",
        Some("/ch/{shard}/{table}"),
    );
    assert_eq!(
        tracker_ddl(&topology),
        tracker_ddl(&cluster("usage_records_local", "usage_type_catalog_local"))
    );
}

// ── Runs against a mocked server ─────────────────────────────────────────────
//
// `clickhouse::test::Mock` serves one queued answer per request, in order, and
// fails the test on an extra request or an unused answer, so each test pins
// the exact statement sequence of a run. A fresh single-node run is: tracker
// probe, tracker DDL, read of the recorded steps, then per step its statements followed by
// the tracker `INSERT`.

mod mocked {
    use std::time::Duration;

    use clickhouse::test::Mock;

    use super::super::{MigrationOptions, migration_names, run_migrations};
    use crate::infra::storage::pool::INSERT_DEDUP_WINDOW_BLOCKS;
    use crate::infra::storage::test_mock::{
        capture, client, cluster_topology, create_sql, fail, ok, rows,
    };
    use crate::infra::storage::topology::Topology;

    const DEADLINE: Duration = Duration::from_secs(5);
    const OPTS: MigrationOptions = MigrationOptions {
        retention_period_secs: 31_536_000,
    };

    fn recorded(mock: &Mock, names: &[&str]) {
        rows(mock, names.iter().map(|n| (*n).to_owned()));
    }

    /// Answer the tracker probe: the connected node lacks the table.
    fn tracker_missing(mock: &Mock) {
        rows(mock, [0_u64]);
    }

    /// Answer the tracker probe: the connected node has the table.
    fn tracker_present(mock: &Mock) {
        rows(mock, [1_u64]);
    }

    #[tokio::test]
    async fn a_fresh_single_node_runs_and_records_every_step() {
        let mock = Mock::new();
        tracker_missing(&mock);
        let tracker = capture(&mock);
        recorded(&mock, &[]);
        let catalog = capture(&mock);
        let records = capture(&mock);
        let first = capture(&mock);
        rows(&mock, [create_sql("", Some(INSERT_DEDUP_WINDOW_BLOCKS))]);
        let second = capture(&mock);

        let ran = run_migrations(&client(&mock), &Topology::SingleNode, OPTS, DEADLINE)
            .await
            .expect("a fresh database migrates");

        assert_eq!(ran, migration_names());
        let tracker = tracker.query().await;
        assert!(
            tracker.contains("CREATE TABLE IF NOT EXISTS usage_collector_migrations"),
            "{tracker}"
        );
        assert!(tracker.contains("ReplacingMergeTree"), "{tracker}");
        assert!(!tracker.contains("ON CLUSTER"), "{tracker}");
        assert!(catalog.query().await.contains("usage_type_catalog"));
        assert!(records.query().await.contains("usage_records"));
        assert!(first.query().await.contains("'m0001_init'"));
        assert!(second.query().await.contains("'m0002_insert_dedup_window'"));
    }

    /// Nothing pending: the tracker probe and the read are the whole run.
    #[tokio::test]
    async fn an_up_to_date_schema_runs_nothing() {
        let mock = Mock::new();
        tracker_present(&mock);
        recorded(&mock, &migration_names());

        let ran = run_migrations(&client(&mock), &Topology::SingleNode, OPTS, DEADLINE)
            .await
            .expect("an up-to-date schema is a no-op");

        assert!(ran.is_empty(), "{ran:?}");
    }

    /// Only the steps the tracker lacks run, and the reconciling step alters
    /// a table that predates the dedup window.
    #[tokio::test]
    async fn only_the_pending_steps_run() {
        let mock = Mock::new();
        tracker_present(&mock);
        recorded(&mock, &["m0001_init"]);
        rows(&mock, [create_sql("", None)]);
        let alter = capture(&mock);
        ok(&mock);

        let ran = run_migrations(&client(&mock), &Topology::SingleNode, OPTS, DEADLINE)
            .await
            .expect("the pending step runs");

        assert_eq!(ran, ["m0002_insert_dedup_window"]);
        assert!(
            alter
                .query()
                .await
                .contains("MODIFY SETTING non_replicated_deduplication_window")
        );
    }

    /// On a cluster the replicated local tables deduplicate on their own, so
    /// the reconciling step sends nothing; the tracker is replicated `ON
    /// CLUSTER`.
    #[tokio::test]
    async fn a_fresh_cluster_runs_every_step_on_cluster() {
        let mock = Mock::new();
        tracker_missing(&mock);
        let tracker = capture(&mock);
        recorded(&mock, &[]);
        // m0001: a local and a Distributed table per logical table.
        let creates: Vec<_> = (0..4).map(|_| capture(&mock)).collect();
        ok(&mock);
        // m0002: nothing but its record.
        ok(&mock);

        let ran = run_migrations(&client(&mock), &cluster_topology(), OPTS, DEADLINE)
            .await
            .expect("a fresh cluster migrates");

        assert_eq!(ran, migration_names());
        let tracker = tracker.query().await;
        assert!(tracker.contains("ON CLUSTER uc"), "{tracker}");
        assert!(
            tracker.contains("ReplicatedReplacingMergeTree"),
            "{tracker}"
        );
        for create in creates {
            let sql = create.query().await;
            assert!(sql.contains("ON CLUSTER uc"), "{sql}");
        }
    }

    /// An up-to-date cluster sends no `ON CLUSTER` statement, so startup does
    /// not wait on every host: the mock fails the test on any extra request.
    #[tokio::test]
    async fn an_up_to_date_cluster_sends_no_ddl() {
        let mock = Mock::new();
        tracker_present(&mock);
        recorded(&mock, &migration_names());

        let ran = run_migrations(&client(&mock), &cluster_topology(), OPTS, DEADLINE)
            .await
            .expect("an up-to-date cluster is a no-op");

        assert!(ran.is_empty(), "{ran:?}");
    }

    #[tokio::test]
    async fn a_failed_tracker_probe_fails_the_run() {
        let mock = Mock::new();
        fail(&mock);

        let err = run_migrations(&client(&mock), &Topology::SingleNode, OPTS, DEADLINE)
            .await
            .expect_err("no probe, no run");

        assert!(
            format!("{err:#}").contains("probing the migration tracking table failed"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn a_tracker_that_cannot_be_created_fails_the_run() {
        let mock = Mock::new();
        tracker_missing(&mock);
        fail(&mock);

        let err = run_migrations(&client(&mock), &Topology::SingleNode, OPTS, DEADLINE)
            .await
            .expect_err("no tracker, no run");

        assert!(
            format!("{err:#}").contains("failed to create the migration tracking table"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn a_failing_step_is_named_and_not_recorded() {
        let mock = Mock::new();
        tracker_missing(&mock);
        ok(&mock);
        recorded(&mock, &[]);
        fail(&mock);

        let err = run_migrations(&client(&mock), &Topology::SingleNode, OPTS, DEADLINE)
            .await
            .expect_err("a failing step fails the run");

        assert!(
            format!("{err:#}").contains("schema migration m0001_init failed"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn a_step_that_cannot_be_recorded_fails_the_run() {
        let mock = Mock::new();
        tracker_missing(&mock);
        ok(&mock);
        recorded(&mock, &[]);
        ok(&mock);
        ok(&mock);
        fail(&mock);

        let err = run_migrations(&client(&mock), &Topology::SingleNode, OPTS, DEADLINE)
            .await
            .expect_err("an unrecorded step fails the run");

        assert!(
            format!("{err:#}").contains("recording an applied migration failed"),
            "{err:#}"
        );
    }
}

// ── Live single-node runs ────────────────────────────────────────────────────

// Run with: cargo test -p cf-gears-clickhouse-usage-collector-plugin --features clickhouse
#[cfg(feature = "clickhouse")]
mod live {
    use std::time::Duration;

    use super::super::{
        MIGRATIONS_TRACKER, MigrationOptions, migration_client, render_ddl, run_migrations,
    };
    use crate::infra::storage::pool::exec_statement;
    use crate::infra::storage::test_ch_server;
    use crate::infra::storage::topology::Topology;

    const DEADLINE: Duration = Duration::from_secs(30);
    const START_BUDGET: Duration = Duration::from_secs(240);
    const OPTS: MigrationOptions = MigrationOptions {
        retention_period_secs: 31_536_000,
    };
    const ALL: [&str; 2] = ["m0001_init", "m0002_insert_dedup_window"];

    async fn fresh_client() -> clickhouse::Client {
        tokio::time::timeout(START_BUDGET, async {
            let port = test_ch_server::server_port()
                .await
                .unwrap_or_else(|e| panic!("the shared ClickHouse test server must come up: {e}"));
            let database = test_ch_server::fresh_database(port)
                .await
                .unwrap_or_else(|e| panic!("the per-test database must be created: {e}"));
            clickhouse::Client::default()
                .with_url(format!("http://127.0.0.1:{port}/"))
                .with_user("default")
                .with_password(test_ch_server::PASSWORD)
                .with_database(database)
        })
        .await
        .unwrap_or_else(|_elapsed| panic!("live bring-up must finish within {START_BUDGET:?}"))
    }

    async fn recorded(client: &clickhouse::Client) -> Vec<String> {
        client
            .query(&format!(
                "SELECT DISTINCT name FROM {MIGRATIONS_TRACKER} ORDER BY name"
            ))
            .fetch_all()
            .await
            .expect("tracking table is readable")
    }

    /// Every timeout the migration budget must cover, and the output mode
    /// that skips inactive hosts, reach the server; a misspelt setting name
    /// would be rejected here rather than silently leave `ON CLUSTER` DDL on
    /// the 180 s default or waiting on a dead host.
    #[tokio::test]
    #[ignore = "requires Docker (testcontainers)"]
    async fn migration_client_raises_every_server_timeout() {
        let client = migration_client(&fresh_client().await, 1234);
        let got: (String, String, String, String) = client
            .query(
                "SELECT toString(getSetting('send_timeout')), \
                        toString(getSetting('receive_timeout')), \
                        toString(getSetting('distributed_ddl_task_timeout')), \
                        toString(getSetting('distributed_ddl_output_mode'))",
            )
            .fetch_one()
            .await
            .expect("reading the effective settings");
        assert_eq!(
            got,
            (
                "1234".to_owned(),
                "1234".to_owned(),
                "1234".to_owned(),
                "throw_only_active".to_owned()
            )
        );
    }

    #[tokio::test]
    #[ignore = "requires Docker (testcontainers)"]
    async fn a_fresh_database_runs_and_records_every_step_once() {
        let client = fresh_client().await;
        let ran = run_migrations(&client, &Topology::SingleNode, OPTS, DEADLINE)
            .await
            .expect("first run");
        assert_eq!(ran, ALL);
        assert_eq!(recorded(&client).await, ALL);

        let again = run_migrations(&client, &Topology::SingleNode, OPTS, DEADLINE)
            .await
            .expect("second run");
        assert!(
            again.is_empty(),
            "a recorded step must not run again: {again:?}"
        );
    }

    /// A deployment from before the tracking table: its schema exists, its
    /// history does not. Every step runs as a no-op and is recorded.
    #[tokio::test]
    #[ignore = "requires Docker (testcontainers)"]
    async fn a_pre_runner_deployment_is_adopted() {
        let client = fresh_client().await;
        for stmt in render_ddl(&Topology::SingleNode, OPTS.retention_period_secs)
            .await
            .expect("render")
        {
            exec_statement(&client, &stmt, DEADLINE)
                .await
                .expect("pre-runner schema");
        }
        client
            .query("INSERT INTO usage_type_catalog (gts_id, kind, metadata_fields, version) VALUES ('g', 'counter', [], 1)")
            .execute()
            .await
            .expect("seed row");

        let ran = run_migrations(&client, &Topology::SingleNode, OPTS, DEADLINE)
            .await
            .expect("adopting run");
        assert_eq!(ran, ALL);
        let rows: u64 = client
            .query("SELECT count() FROM usage_type_catalog")
            .fetch_one()
            .await
            .unwrap();
        assert_eq!(rows, 1, "existing data must survive adoption");
    }

    /// Replicas starting together: no lock, so both may run every step.
    #[tokio::test]
    #[ignore = "requires Docker (testcontainers)"]
    async fn concurrent_runs_both_succeed() {
        let client = fresh_client().await;
        let (a, b) = tokio::join!(
            run_migrations(&client, &Topology::SingleNode, OPTS, DEADLINE),
            run_migrations(&client, &Topology::SingleNode, OPTS, DEADLINE),
        );
        a.expect("first concurrent run");
        b.expect("second concurrent run");
        assert_eq!(recorded(&client).await, ALL);
    }
}
