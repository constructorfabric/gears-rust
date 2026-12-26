//! `PostgreSQL` in a container, and what it says about itself.
//!
//! All profiles are databases of one server, so they have the same settings and
//! the same machine, and they can be measured in turns.

use anyhow::{Context, Result, anyhow, ensure};
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbBackend, FromQueryResult,
    Statement, TransactionTrait,
};
use serde::Serialize;
use testcontainers::ImageExt;
use uuid::Uuid;

use crate::common::pg::{PgHarness, bring_up};

/// Not on the default path: that one is a tmpfs, whose memory would not be
/// enough for the largest profile.
const DATA_DIRECTORY: &str = "/bench/pgdata";

/// Nothing here is tuned for the read. All but the first two make the load of the
/// links faster and smaller: a database that is lost with the server is no loss.
const SETTINGS: [&str; 6] = [
    "shared_preload_libraries=pg_stat_statements",
    "shared_buffers=512MB",
    "maintenance_work_mem=256MB",
    "fsync=off",
    // Nothing goes to the log for a table that is filled in the transaction that
    // has emptied it, and for a new index.
    "wal_level=minimal",
    "max_wal_senders=0",
];

pub struct Server {
    postgres: PgHarness,
}

/// The machine that the database runs on.
#[derive(Debug, Serialize, FromQueryResult)]
pub struct Facts {
    pub version: String,
    /// The settings that are not the default ones, and the ones that a reader of
    /// the numbers asks for.
    pub settings: String,
    pub cpus: i64,
    pub memory_mib: i64,
    /// The load of the last 1, 5 and 15 minutes.
    pub load: String,
}

/// What the server counted for the reads of one database.
#[derive(Clone, Copy, Debug, Serialize, FromQueryResult)]
pub struct ReadCounts {
    pub calls: i64,
    /// Without the network and the client.
    pub mean_ms: f64,
    /// Pages of 8 KiB that were in the shared buffers.
    pub hits: i64,
    /// Pages that were not.
    pub reads: i64,
}

impl Server {
    pub async fn start() -> Result<Self> {
        let settings = SETTINGS.iter().flat_map(|setting| ["-c", setting]);
        // The name tells whose container it is if this program is killed.
        let request = test_containers::postgres()
            .with_container_name(format!("am-membership-reader-{}", Uuid::new_v4().simple()))
            .with_env_var("PGDATA", DATA_DIRECTORY)
            .with_cmd(settings);
        let postgres = bring_up(request).await.context("PostgreSQL in Docker")?;
        let server = Self { postgres };
        let extension = "CREATE EXTENSION pg_stat_statements";
        server.admin().execute_unprepared(extension).await?;
        Ok(server)
    }

    /// A connection that no measured read uses.
    fn admin(&self) -> &DatabaseConnection {
        &self.postgres.ddl_conn
    }

    /// The DSN of a new database.
    pub async fn database(&self, name: &str) -> String {
        self.postgres.database(name).await
    }

    pub async fn facts(&self) -> Result<Facts> {
        let sql = "SELECT version(),
                (SELECT string_agg(name || '=' || current_setting(name), ', ' ORDER BY name)
                   FROM pg_settings
                  WHERE source = 'command line' OR name IN ('effective_cache_size', 'jit', 'max_connections', 'random_page_cost',
                                 'work_mem', 'autovacuum')) AS settings,
                (SELECT count(*) FROM regexp_matches(pg_read_file('/proc/cpuinfo'),
                                                     '^processor', 'gn')) AS cpus,
                substring(pg_read_file('/proc/meminfo') FROM 'MemTotal: +([0-9]+)')::bigint / 1024
                    AS memory_mib,
                substring(pg_read_file('/proc/loadavg') FROM '^[0-9.]+ [0-9.]+ [0-9.]+') AS load";
        one(self.admin(), sql).await
    }

    /// Fail if the disk of the container has less than three times `needed`
    /// free: the links, the indexes and the files that the server needs to build
    /// them, and the disk belongs to others too.
    pub async fn demand_disk(&self, needed: u64) -> Result<()> {
        #[derive(FromQueryResult)]
        struct Line {
            line: String,
        }
        let tx = self.admin().begin().await?;
        tx.execute_unprepared(&format!(
            "CREATE TEMP TABLE disk (line text) ON COMMIT DROP;
             COPY disk FROM PROGRAM 'df -Pk {DATA_DIRECTORY} | tail -n 1'"
        ))
        .await?;
        let Line { line } = one(&tx, "SELECT line FROM disk").await?;
        tx.commit().await?;
        let free = line.split_whitespace().nth(3).and_then(|n| n.parse().ok());
        let free: u64 = free.with_context(|| format!("df said: {line}"))?;
        let (free, needed) = (free >> 10, needed >> 20);
        ensure!(
            free >= 3 * needed,
            "the disk of the Docker host has {free} MiB free. The links need about {needed}, and \
             the benchmark starts only with three times as much"
        );
        Ok(())
    }

    /// The time that all processes of the container have used so far, in
    /// seconds of one CPU.
    pub async fn cpu_seconds(&self) -> Result<f64> {
        #[derive(FromQueryResult)]
        struct Used {
            seconds: f64,
        }
        let sql = "SELECT substring(pg_read_file('/sys/fs/cgroup/cpu.stat')
                                    FROM 'usage_usec ([0-9]+)')::float8 / 1e6 AS seconds";
        let Used { seconds } = one(self.admin(), sql).await?;
        Ok(seconds)
    }

    /// Start to count the statements from zero.
    pub async fn reset_counts(&self) -> Result<()> {
        let reset = "SELECT pg_stat_statements_reset()";
        self.admin().execute_unprepared(reset).await?;
        Ok(())
    }

    /// The counts since [`Self::reset_counts`] of every statement in the
    /// database that reads the links.
    pub async fn read_counts(&self, database: &str) -> Result<ReadCounts> {
        let sql = format!(
            "SELECT coalesce(sum(calls), 0)::bigint AS calls,
                    coalesce(sum(total_exec_time) / nullif(sum(calls), 0), 0)::float8 AS mean_ms,
                    coalesce(sum(shared_blks_hit), 0)::bigint AS hits,
                    coalesce(sum(shared_blks_read), 0)::bigint AS reads
               FROM pg_stat_statements
               JOIN pg_database ON oid = dbid AND datname = '{database}'
              WHERE query LIKE '%user_group_memberships%'"
        );
        one(self.admin(), &sql).await
    }
}

/// A connection for everything that is not measured. Its statements are not
/// logged: some have the ids of the whole deployment in their text.
pub async fn connect(dsn: &str) -> Result<DatabaseConnection> {
    let mut options = ConnectOptions::new(dsn);
    options.max_connections(2).sqlx_logging(false);
    Ok(Database::connect(options).await?)
}

/// The only row of a query.
pub async fn one<T: FromQueryResult>(db: &impl ConnectionTrait, sql: &str) -> Result<T> {
    let row = db
        .query_one_raw(Statement::from_string(DbBackend::Postgres, sql))
        .await?;
    let row = row.ok_or_else(|| anyhow!("no row for {sql}"))?;
    Ok(T::from_query_result(&row, "")?)
}
