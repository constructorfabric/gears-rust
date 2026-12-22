//! The reports service process and its two configuration files, behind
//! [`super`].

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use event_broker_expense_reports_test_idp::TestIdp;
use sea_orm::prelude::Uuid;
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbBackend, FromQueryResult,
    Statement,
};
use tempfile::TempDir;

use super::binaries::Binaries;
use super::broker::{EventBases, RunningBroker};
use super::flight_control::FlightControl;
use super::policy::Policy;
use super::process::{Finished, LoopbackPort, Output, START_BOUND, Spawned};
use super::secrets::{PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET};

/// The value of each static `endpoint:` that names flight-control's
/// api-gateway: the registry of the reports gear, authn-resolver and the OIDC
/// plugin.
const FLIGHT_CONTROL_ENDPOINT: &str = "\"http://flight-control:8087\"";

/// How many lines of each committed file hold [`FLIGHT_CONTROL_ENDPOINT`].
const FLIGHT_CONTROL_ENDPOINTS: usize = 3;

/// The value of the static `endpoint:` that names the policy process: the
/// reports gear's PDP.
const POLICY_ENDPOINT: &str = "\"http://policy:8082\"";

/// How many lines of each committed file hold [`POLICY_ENDPOINT`].
const POLICY_ENDPOINTS: usize = 1;

/// The OIDC plugin's trusted issuer, found by its key after the indentation.
const ISSUER_KEY: &str = "- issuer: ";

/// The two `discovery_url` lines: the trusted issuer's and `s2s_oauth`'s.
const DISCOVERY_KEY: &str = "discovery_url: ";

/// How many lines of each committed file start with [`DISCOVERY_KEY`].
const DISCOVERY_LINES: usize = 2;

/// The OIDC plugin's CA bundle list.
const CA_PATHS_KEY: &str = "custom_ca_certificate_paths: ";

/// The worker's token issuer, `worker_token_issuer.url`, found by its key
/// after the indentation.
const TOKEN_ISSUER_KEY: &str = "url: ";

/// The CA bundle list of the worker's token issuer.
const TOKEN_ISSUER_CA_PATHS_KEY: &str = "ca_certificate_paths: ";

/// The broker the reports gear reaches, `broker_url`, found by its key after
/// the indentation: one line in each committed file.
const BROKER_URL_KEY: &str = "broker_url: ";

/// The value of `broker_url` in each committed file.
const BROKER_URL: &str = "\"http://event-broker:8081\"";

/// The longest one `/readyz` request of [`Service::readyz`] waits for its
/// answer. The probe runs the gears' checks, each bounded by the runtime, or
/// reuses their report of the last 2 s (`libs/toolkit/src/healthcheck.rs:217`),
/// so it answers well within this on loopback.
const READYZ_BOUND: Duration = Duration::from_secs(10);

/// The variable a worker reads its replica id from.
const REPLICA_ID_VARIABLE: &str = "REPLICA_ID";

/// The replica id every worker process gets unless the test's [`Changes`]
/// set or unset [`REPLICA_ID_VARIABLE`].
const WORKER_REPLICA_ID: &str = "reports-worker-0";

/// The variable both committed files name as the reports database's DSN.
const REPORTS_DATABASE_VARIABLE: &str = "REPORTS_DATABASE_URL";

/// The reports database's SQLite file, in the directory that holds it.
const REPORTS_DATABASE_FILE: &str = "reports.db";

/// The outbox lease a processor holds a partition for
/// (`libs/toolkit-db/src/outbox/types.rs:198`): the most
/// [`ReportsDatabase::longest_lease_left`] can read.
/// [`Service::start_after_leases`] asserts its wait stays within this lease
/// plus [`LEASE_SLACK`], so a changed lease fails there instead of slowing
/// the test.
const LEASE: Duration = Duration::from_secs(30);

/// Added to [`ReportsDatabase::longest_lease_left`] before a start that waits
/// out the leases: `locked_until` and `datetime('now')` compare in whole
/// seconds (`libs/toolkit-db/src/outbox/statements.rs:919-922`), so a lease is
/// free only from the second after `locked_until`.
const LEASE_SLACK: Duration = Duration::from_secs(1);

/// The longest a statement of the test waits for SQLite's lock while a worker
/// uses the file. The worker's pool sets no journal mode, so the file keeps
/// SQLite's rollback journal (`libs/toolkit-db/src/options.rs:463-470`; sqlx
/// sets none unless asked, `sqlx-sqlite` 0.9.0 `src/options/mod.rs:179-183`):
/// a write waits while a worker transaction holds the writer lock, and a read
/// waits while a worker commit holds it exclusively. Each worker transaction
/// is a few statements on a local file, so it holds the lock for milliseconds;
/// 5 s is the busy timeout the worker's own connections wait for the same lock
/// (sqlx's default, `src/options/mod.rs:203`).
const LIVE_BUSY_BOUND: Duration = Duration::from_secs(5);

/// The SQLite file several service processes of one test use as the reports
/// database.
///
/// A test passes [`Self::config_dsn`] as `REPORTS_DATABASE_URL` in the [`Changes`] of
/// every process that must share it, and declares this value before those
/// processes, so it is dropped after them. Dropping it removes the file's
/// directory. The test itself reads and writes the file
/// ([`Self::execute`], [`Self::rows`], [`Self::longest_lease_left`]) only
/// between its processes' runs, but for [`Self::execute_while_used`] and
/// [`Self::read_rows_while_used`], which wait for the lock a running worker
/// may hold.
#[derive(Debug)]
pub struct ReportsDatabase {
    // The file's directory: its path gives the DSN, and dropping it removes
    // the directory.
    directory: TempDir,
}

impl ReportsDatabase {
    /// A new, empty directory for the file; the first process that connects
    /// creates the file.
    ///
    /// # Panics
    ///
    /// Panics if the directory cannot be created.
    pub fn create() -> Self {
        let directory =
            TempDir::new().unwrap_or_else(|error| panic!("create a database dir: {error}"));
        Self { directory }
    }

    /// The DSN of the file for the test's own direct connections: percent-escaped as sqlx
    /// reads it. A process's `REPORTS_DATABASE_URL` takes [`Self::config_dsn`] instead.
    pub fn dsn(&self) -> String {
        Self::dsn_in(self.directory.path())
    }

    /// The DSN of the file as toolkit-db takes a gear's `dsn`: `sqlite://`, the raw path and
    /// `?mode=rwc`. Gear config does not percent-decode, so it must not carry
    /// [`Self::dsn`]'s escapes, which would name another file when the directory has a `%` or
    /// `#`. A `?` in the directory cannot be written in a DSN at all.
    pub fn config_dsn(&self) -> String {
        Self::config_dsn_in(self.directory.path())
    }

    /// `text`, a UUID, as a value to bind to a `?` of this file's statements:
    /// a `Uuid`, which sea-orm stores on SQLite as the worker's own writes do.
    ///
    /// # Panics
    ///
    /// Panics if `text` is not a UUID.
    pub fn uuid_value(text: &str) -> sea_orm::Value {
        Uuid::parse_str(text)
            .unwrap_or_else(|error| panic!("parse {text:?}: {error}"))
            .into()
    }

    /// The [`Changes`] that point a process at the file: only
    /// `REPORTS_DATABASE_URL`, set to [`Self::config_dsn`].
    pub fn changes(&self) -> Changes {
        Changes {
            env: vec![(REPORTS_DATABASE_VARIABLE, self.config_dsn())],
            unset: Vec::new(),
            line_edits: Vec::new(),
        }
    }

    /// Runs one statement, `sql` with `values` bound to its `?`s, on a
    /// connection of its own, closed before it returns, and returns how many
    /// rows it changed. A test calls it only while no process uses the file:
    /// before the first start or after a [`Service::stop`].
    ///
    /// # Panics
    ///
    /// Panics if the file cannot be opened, the statement fails or the
    /// connection does not close.
    pub async fn execute(&self, sql: &str, values: Vec<sea_orm::Value>) -> u64 {
        let connection = self.connect().await;
        let result = connection
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                sql,
                values,
            ))
            .await
            .unwrap_or_else(|error| panic!("run {sql:?}: {error}"));
        Self::close(connection).await;
        result.rows_affected()
    }

    /// The rows `sql`, with `values` bound to its `?`s, selects, each as a
    /// JSON object of its columns, read on a connection of its own, closed
    /// before it returns. A `UUID` column reads as its hyphenated text. As
    /// for [`Self::execute`], only while no process uses the file.
    ///
    /// # Panics
    ///
    /// Panics if the file cannot be opened, the query fails or the connection
    /// does not close.
    pub async fn rows(&self, sql: &str, values: Vec<sea_orm::Value>) -> Vec<serde_json::Value> {
        let connection = self.connect().await;
        let rows = serde_json::Value::find_by_statement(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            sql,
            values,
        ))
        .all(&connection)
        .await
        .unwrap_or_else(|error| panic!("read {sql:?}: {error}"));
        Self::close(connection).await;
        rows
    }

    /// Runs one statement, `sql`, while a worker uses the file, as
    /// [`Self::execute`] does, on a connection of its own that waits up to
    /// [`LIVE_BUSY_BOUND`] for SQLite's lock, closed before it returns. The
    /// worker's connections see the change at their next statement.
    ///
    /// # Panics
    ///
    /// Panics if the file cannot be opened, the statement fails, the lock is
    /// still held after [`LIVE_BUSY_BOUND`] or the connection does not close.
    pub async fn execute_while_used(&self, sql: &str) -> u64 {
        let connection = self.connect_while_used().await;
        let result = connection
            .execute_raw(Statement::from_string(DbBackend::Sqlite, sql))
            .await
            .unwrap_or_else(|error| panic!("run {sql:?}: {error}"));
        Self::close(connection).await;
        result.rows_affected()
    }

    /// The rows `sql`, with `values` bound to its `?`s, selects while a worker
    /// uses the file, as [`Self::rows`] reads them, on a connection of its own
    /// that waits up to [`LIVE_BUSY_BOUND`] for SQLite's lock, closed before it
    /// returns.
    ///
    /// # Panics
    ///
    /// Panics if the file cannot be opened, the query fails, the lock is still
    /// held after [`LIVE_BUSY_BOUND`] or the connection does not close.
    pub async fn read_rows_while_used(
        &self,
        sql: &str,
        values: Vec<sea_orm::Value>,
    ) -> Vec<serde_json::Value> {
        let connection = self.connect_while_used().await;
        let rows = serde_json::Value::find_by_statement(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            sql,
            values,
        ))
        .all(&connection)
        .await
        .unwrap_or_else(|error| panic!("read {sql:?}: {error}"));
        Self::close(connection).await;
        rows
    }

    /// How long the longest outbox lease still held in the file runs, by
    /// SQLite's clock in whole seconds: zero when no lease is held or every
    /// held one has run out. A killed worker leaves the lease its results
    /// processor held on a queue partition (`toolkit_outbox_processor`,
    /// `libs/toolkit-db/src/outbox/tables.rs:3`, `migrations.rs:740-751`), for
    /// 30 s from when it took it (`libs/toolkit-db/src/outbox/types.rs:198`).
    /// Another processor takes that partition only once `locked_until` is
    /// before `datetime('now')`
    /// (`libs/toolkit-db/src/outbox/statements.rs:919-922`). As for
    /// [`Self::rows`], only while no process uses the file, on a connection of
    /// its own, closed before it returns.
    ///
    /// # Panics
    ///
    /// As [`Self::rows`] does, so also when no process has created the outbox
    /// tables in the file yet.
    pub async fn longest_lease_left(&self) -> Duration {
        // A computed column has no declared type, so it is read as an integer,
        // not through the JSON of `Self::rows`.
        let sql = "SELECT MAX(0, COALESCE(MAX(CAST(strftime('%s', locked_until) AS INTEGER) \
                   - CAST(strftime('%s', 'now') AS INTEGER)), 0)) AS seconds_left \
                   FROM toolkit_outbox_processor WHERE locked_by IS NOT NULL";
        let connection = self.connect().await;
        let row = connection
            .query_one_raw(Statement::from_string(DbBackend::Sqlite, sql))
            .await
            .unwrap_or_else(|error| panic!("read {sql:?}: {error}"));
        Self::close(connection).await;
        let Some(row) = row else {
            panic!("no row of the longest lease: {sql:?}");
        };
        let seconds: i64 = row
            .try_get("", "seconds_left")
            .unwrap_or_else(|error| panic!("read the longest lease's seconds: {error}"));
        let seconds = u64::try_from(seconds)
            .unwrap_or_else(|error| panic!("a lease of {seconds} s left: {error}"));
        Duration::from_secs(seconds)
    }

    async fn connect(&self) -> DatabaseConnection {
        let dsn = self.dsn();
        Database::connect(dsn.as_str())
            .await
            .unwrap_or_else(|error| panic!("open {dsn}: {error}"))
    }

    /// One connection to the file whose statements wait up to
    /// [`LIVE_BUSY_BOUND`] for SQLite's lock.
    async fn connect_while_used(&self) -> DatabaseConnection {
        let dsn = self.dsn();
        let mut options = ConnectOptions::new(dsn.as_str());
        options
            .max_connections(1)
            .map_sqlx_sqlite_opts(|options| options.busy_timeout(LIVE_BUSY_BOUND));
        Database::connect(options)
            .await
            .unwrap_or_else(|error| panic!("open {dsn}: {error}"))
    }

    async fn close(connection: DatabaseConnection) {
        connection
            .close()
            .await
            .unwrap_or_else(|error| panic!("close the reports database: {error}"));
    }

    /// The DSN of [`REPORTS_DATABASE_FILE`] in `directory`, an absolute path:
    /// `sqlite://`, the path and `?mode=rwc`. toolkit-db takes the path,
    /// drops the query and creates the file when it is missing.
    fn dsn_in(directory: &Path) -> String {
        format!(
            "{}?mode=rwc",
            toolkit_db::sqlite_file_dsn(&directory.join(REPORTS_DATABASE_FILE))
                .unwrap_or_else(|error| panic!("SQLite test path is UTF-8: {error}"))
        )
    }

    /// The gear-config DSN of [`REPORTS_DATABASE_FILE`] in `directory`: see [`Self::config_dsn`].
    fn config_dsn_in(directory: &Path) -> String {
        let file = directory.join(REPORTS_DATABASE_FILE);
        format!(
            "sqlite://{}?mode=rwc",
            file.to_str()
                .unwrap_or_else(|| panic!("SQLite test path is UTF-8: {}", file.display()))
        )
    }
}

/// Which committed file, and so which role, a service process runs with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// `service.yaml`.
    Api,
    /// `service-worker.yaml`, the only file that names the worker secrets.
    Worker,
}

impl Role {
    /// The committed file: `examples/event-broker-expense-reports/deploy/compose/config/<file>`.
    pub fn committed_path(self) -> PathBuf {
        let file = match self {
            Self::Api => "service.yaml",
            Self::Worker => "service-worker.yaml",
        };
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../deploy/compose/config")
            .join(file)
    }

    /// The process's name in panics and in the output it writes on drop.
    fn process_name(self) -> &'static str {
        match self {
            Self::Api => "reports-api",
            Self::Worker => "reports-worker",
        }
    }
}

/// The processes a service runs against and the secrets the harness hands
/// it: the platform secret to every service process, the two worker client
/// secrets to worker processes only.
#[derive(Clone, Copy)]
pub struct Topology<'a> {
    pub binaries: &'a Binaries,
    pub idp: &'a TestIdp,
    /// Flight-control, reached only through the proof that the broker's job
    /// published the event base types to its registry: no service starts
    /// before the job.
    pub bases: &'a EventBases<'a>,
    pub policy: &'a Policy,
    pub platform_secret: &'a str,
    /// `WORKER_A_CLIENT_SECRET` and `WORKER_B_CLIENT_SECRET`.
    pub worker_secrets: [&'a str; 2],
    /// Where the copy's `broker_url` points.
    broker: BrokerEndpoint<'a>,
}

impl<'a> Topology<'a> {
    /// The topology with the tests' secrets ([`PLATFORM_SECRET`],
    /// [`WORKER_A_SECRET`], [`WORKER_B_SECRET`]), after the broker's job
    /// published the event base types, with the policy running and
    /// `broker_url` as committed. A test that needs another secret sets the
    /// field over it.
    pub fn new(
        binaries: &'a Binaries,
        idp: &'a TestIdp,
        bases: &'a EventBases<'a>,
        policy: &'a Policy,
    ) -> Self {
        Self {
            binaries,
            idp,
            bases,
            policy,
            platform_secret: PLATFORM_SECRET,
            worker_secrets: [WORKER_A_SECRET, WORKER_B_SECRET],
            broker: BrokerEndpoint::Committed,
        }
    }

    /// The same topology with `broker_url` pointing at `broker`. It takes the
    /// running broker, so no service it starts runs before the broker.
    pub fn with_running_broker(self, broker: &'a RunningBroker) -> Self {
        Self {
            broker: BrokerEndpoint::Running(broker),
            ..self
        }
    }
}

impl std::fmt::Debug for Topology<'_> {
    /// Names the processes, never the secrets.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Topology")
            .field("binaries", self.binaries)
            .field("idp", &self.idp.issuer())
            .field("bases", self.bases)
            .field("policy", &self.policy.url(""))
            .field("broker", &self.broker)
            .finish_non_exhaustive()
    }
}

/// Where a copy of a committed file points `broker_url`.
#[derive(Clone, Copy)]
enum BrokerEndpoint<'a> {
    /// At this running broker.
    Running(&'a RunningBroker),
    /// As committed: the process reaches no broker.
    Committed,
}

impl std::fmt::Debug for BrokerEndpoint<'_> {
    /// Names the running broker by its URL.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Running(broker) => f.debug_tuple("Running").field(&broker.url("")).finish(),
            Self::Committed => f.write_str("Committed"),
        }
    }
}

/// Where a copy of a committed file points the static endpoint that names the
/// policy process.
#[derive(Debug, Clone, Copy)]
enum PolicyEndpoint<'a> {
    /// At this running policy process.
    Running(&'a Policy),
    /// As committed: the process never calls the PDP.
    Committed,
}

/// What a copy of a committed file points at, besides the test's [`Changes`].
#[derive(Debug, Clone, Copy)]
struct CopyTargets<'a> {
    /// The issuer of the OIDC plugin's lines and of the worker's token issuer,
    /// and the CA bundle both trust.
    idp: &'a TestIdp,
    /// Whose api-gateway each flight-control `endpoint:` names.
    flight_control: &'a FlightControl,
    policy: PolicyEndpoint<'a>,
    broker: BrokerEndpoint<'a>,
}

/// One more line of the committed file a test replaces: the line that starts
/// with `line_start` becomes `replacement`.
#[derive(Debug, Clone)]
pub struct LineEdit {
    pub line_start: &'static str,
    pub replacement: String,
}

/// What a test changes for one run: variables set on the process, variables
/// the harness would set that stay unset, and lines of the committed file
/// replaced in its copy.
#[derive(Debug, Clone, Default)]
pub struct Changes {
    pub env: Vec<(&'static str, String)>,
    pub unset: Vec<&'static str>,
    pub line_edits: Vec<LineEdit>,
}

/// `reports-oop run` on loopback in one role,
/// killed when dropped.
///
/// It runs with a copy of the role's committed file in its home directory,
/// in which exactly these lines differ (asserted each time the copy is
/// written): each static `endpoint:` points at flight-control's api-gateway or
/// at the policy process by its value, and the OIDC plugin's `issuer`, both
/// `discovery_url` lines and `custom_ca_certificate_paths`, and the worker's
/// token issuer's `url` and `ca_certificate_paths`, name the `TestIdp`, and
/// `broker_url` names the running broker of a topology made
/// [`Topology::with_running_broker`] (else it stays as committed); plus the
/// lines of the test's [`Changes`]. Through the `APP__` environment layer it
/// gets its home directory, a free loopback listen and advertise address (a
/// loopback advertise address allowed), the platform secret and JSON console
/// logs; the Directory's endpoint comes as `TOOLKIT_DIRECTORY_ENDPOINT`, and a
/// worker gets `WORKER_A_CLIENT_SECRET`, `WORKER_B_CLIENT_SECRET` and
/// `REPLICA_ID` ([`WORKER_REPLICA_ID`], which the test's [`Changes`] may set
/// or unset).
/// `REPORTS_DATABASE_URL` names the SQLite file `reports.db` in the process's
/// own home directory, so no two processes migrate one file; a test that
/// shares one file sets the variable to a [`ReportsDatabase`]'s DSN in its
/// [`Changes`]. A variable the test's [`Changes`] name in `unset` stays unset.
#[derive(Debug)]
pub struct Service {
    // Declared first, so the process is killed before its directory goes.
    process: Spawned,
    // Held only to remove the home directory when the value is dropped.
    _home: TempDir,
    /// The port of the process's listener, which serves its probes.
    port: LoopbackPort,
}

impl Service {
    /// Starts the service in `role` and waits until it answers `/readyz` 200:
    /// a worker answers 200 once every tenant consumer joined its group.
    ///
    /// # Panics
    ///
    /// Panics if a file cannot be written or the copy changes other lines,
    /// or with the process's output if it exits or is not ready within the
    /// start bound.
    pub async fn start(topology: &Topology<'_>, role: Role) -> Self {
        Self::start_with(topology, role, &Changes::default()).await
    }

    /// Starts the service in `role` with `changes` and waits until it answers
    /// `/readyz` 200.
    ///
    /// # Panics
    ///
    /// As [`Self::start`].
    pub async fn start_with(topology: &Topology<'_>, role: Role, changes: &Changes) -> Self {
        let deadline = tokio::time::Instant::now() + START_BOUND;
        let (mut process, home, port) = Self::spawn(topology, role, changes);
        process
            .wait_until_ready_by(&format!("{}/readyz", port.url()), deadline)
            .await;
        Self {
            process,
            _home: home,
            port,
        }
    }

    /// Starts the service in `role` with `changes` and waits only until its
    /// listener answers `/healthz` 200, for a process whose `/readyz` is not
    /// expected to answer 200 yet: a worker before every tenant consumer
    /// joined its group.
    ///
    /// # Panics
    ///
    /// As [`Self::start`], with the listener's `/healthz` in place of
    /// `/readyz`.
    pub async fn start_unready(topology: &Topology<'_>, role: Role, changes: &Changes) -> Self {
        let deadline = tokio::time::Instant::now() + START_BOUND;
        let (mut process, home, port) = Self::spawn(topology, role, changes);
        process
            .wait_until_ready_by(&format!("{}/healthz", port.url()), deadline)
            .await;
        Self {
            process,
            _home: home,
            port,
        }
    }

    /// The status of one `/readyz` request, bounded by [`READYZ_BOUND`].
    ///
    /// # Panics
    ///
    /// Panics if the request gets no answer.
    pub async fn readyz(&self) -> reqwest::StatusCode {
        let url = format!("{}/readyz", self.port.url());
        reqwest::Client::builder()
            .timeout(READYZ_BOUND)
            .build()
            .unwrap_or_else(|error| panic!("build the readyz client: {error}"))
            .get(&url)
            .send()
            .await
            .unwrap_or_else(|error| panic!("GET {url}: {error}"))
            .status()
    }

    /// Waits until the process answers `/readyz` 200, within the start bound
    /// of the call, as [`Self::start`] waits.
    ///
    /// # Panics
    ///
    /// With the process's output if it exits, or is not ready within the
    /// start bound.
    pub async fn wait_until_ready(&mut self) {
        self.process
            .wait_until_ready(&format!("{}/readyz", self.port.url()))
            .await;
    }

    /// Starts the service in `role` on `database`, as [`Self::start_with`]
    /// with [`ReportsDatabase::changes`], once every outbox lease a killed
    /// process left in the file ran out: it first waits
    /// [`ReportsDatabase::longest_lease_left`] plus [`LEASE_SLACK`]. A
    /// processor that finds a partition's lease held tries again only on its
    /// next wake (`libs/toolkit-db/src/outbox/strategy.rs:555-558`,
    /// `libs/toolkit-taskward/src/task.rs:229-246`): a new result, or its
    /// poker (`libs/toolkit-db/src/outbox/builder.rs:66`), which a worker
    /// runs every `RESULTS_SAFETY_NET`
    /// (`examples/event-broker-expense-reports/reports/reports/src/worker/start.rs`),
    /// not when the lease runs out. Started earlier, a successor would publish
    /// nothing from that partition until the lease ran out, plus up to that
    /// interval; the wait keeps the lease out of a test's bound on the
    /// restarted process's first result.
    ///
    /// # Panics
    ///
    /// As [`ReportsDatabase::longest_lease_left`] and [`Self::start`].
    pub async fn start_after_leases(
        topology: &Topology<'_>,
        role: Role,
        database: &ReportsDatabase,
    ) -> Self {
        let wait = database.longest_lease_left().await + LEASE_SLACK;
        assert!(
            wait <= LEASE + LEASE_SLACK,
            "the longest lease still held runs {wait:?}, above the outbox lease of {LEASE:?} \
             plus its whole-seconds slack; the start would wait out a lease this harness does \
             not model"
        );
        tokio::time::sleep(wait).await;
        Self::start_with(topology, role, &database.changes()).await
    }

    /// Starts the service in `role` with `changes` and waits for it to exit,
    /// polling `/readyz` meanwhile.
    ///
    /// # Panics
    ///
    /// As [`Self::start`] for the setup; with the process's output if it
    /// answers `/readyz` 200, or has not exited within the start bound.
    pub async fn run_to_exit(topology: &Topology<'_>, role: Role, changes: &Changes) -> Finished {
        let (process, home, port) = Self::spawn(topology, role, changes);
        let finished = process
            .wait_for_exit_never_ready(&format!("{}/readyz", port.url()))
            .await;
        drop(home);
        finished
    }

    /// Runs `reports-oop --config <committed file>
    /// check` for `role`'s file with only two values set: the platform secret
    /// as `APP__OOP_HTTP__INTERNAL_AUTH__SECRET`, which every load of the file
    /// needs, and `HOME`, a `TempDir`, so the stock `~/...` home directory the
    /// load creates lands there. No worker secret is set.
    ///
    /// `check` serves nothing, so the wait polls `/readyz` on a free loopback
    /// port no process listens on, and a 200 there fails the run.
    ///
    /// # Panics
    ///
    /// Panics if the process cannot start, answers that `/readyz` 200, or does
    /// not end within the start bound.
    pub async fn check_committed(
        binaries: &Binaries,
        role: Role,
        platform_secret: &str,
    ) -> Finished {
        let home = TempDir::new().unwrap_or_else(|error| panic!("create a home dir: {error}"));
        let port = LoopbackPort::free();
        let mut command = Spawned::command(&binaries.service());
        command
            .arg("--config")
            .arg(role.committed_path())
            .arg("check")
            .env("HOME", home.path())
            .env("APP__OOP_HTTP__INTERNAL_AUTH__SECRET", platform_secret);
        let finished = Spawned::spawn(role.process_name(), command, &[platform_secret])
            .wait_for_exit_never_ready(&format!("{}/readyz", port.url()))
            .await;
        drop(home);
        finished
    }

    /// Runs `reports-oop --config <copy of
    /// service.yaml> publish-gts --registry <flight-control's api-gateway>`
    /// with the platform `secret` to its end, whatever its exit status. It
    /// takes the proof that the broker's job published the event base types to
    /// that flight-control, so it never runs before that job.
    ///
    /// The copy is the api role's, pointed as for [`Self::start`] but for the
    /// policy's endpoint, kept as committed: the job calls no PDP. Through the
    /// `APP__` environment layer it gets only its home directory and the
    /// platform secret: no worker secret, no Directory endpoint, and the
    /// console logs as configured.
    ///
    /// # Panics
    ///
    /// Panics if a file cannot be written or the copy changes other lines,
    /// or with the process's output if it does not end within the start bound.
    pub async fn publish_gts(
        binaries: &Binaries,
        idp: &TestIdp,
        bases: &EventBases<'_>,
        secret: &str,
    ) -> Finished {
        let home = TempDir::new().unwrap_or_else(|error| panic!("create a home dir: {error}"));
        let committed_path = Role::Api.committed_path();
        let committed = std::fs::read_to_string(&committed_path)
            .unwrap_or_else(|error| panic!("read {}: {error}", committed_path.display()));
        let targets = CopyTargets {
            idp,
            flight_control: bases.flight_control(),
            policy: PolicyEndpoint::Committed,
            broker: BrokerEndpoint::Committed,
        };
        let copy = Self::pointed_at(&committed, &targets, home.path(), &Changes::default());
        let config_path = home.path().join("service.yaml");
        std::fs::write(&config_path, copy)
            .unwrap_or_else(|error| panic!("write {}: {error}", config_path.display()));
        let mut command = Spawned::command(&binaries.service());
        command
            .arg("--config")
            .arg(&config_path)
            .arg("publish-gts")
            .arg("--registry")
            .arg(bases.flight_control().url(""))
            .env("APP__SERVER__HOME_DIR", home.path())
            .env("APP__OOP_HTTP__INTERNAL_AUTH__SECRET", secret);
        let finished = Spawned::run_to_end("reports-publish-gts", command, &[secret]).await;
        drop(home);
        finished
    }

    /// Runs `reports-oop --config <committed file>
    /// migrate` for `role`'s file to its end, whatever its exit status. The
    /// committed file is used as it is: `migrate` calls none of the endpoints
    /// it names.
    ///
    /// Through the `APP__` environment layer it gets its home directory, a
    /// `TempDir`, the `platform_secret`, which every load of the file needs,
    /// and JSON console logs; `REPORTS_DATABASE_URL` names `reports.db` in
    /// that home directory. Then `changes`' variables are set and its `unset`
    /// ones removed; it has no line edits, since no copy is written.
    ///
    /// # Panics
    ///
    /// Panics if `changes` has line edits, if the process cannot start, or
    /// with its output if it does not end within the start bound.
    pub async fn migrate(
        binaries: &Binaries,
        role: Role,
        platform_secret: &str,
        changes: &Changes,
    ) -> Finished {
        assert!(
            changes.line_edits.is_empty(),
            "migrate runs the committed file, which takes no line edits"
        );
        let home = TempDir::new().unwrap_or_else(|error| panic!("create a home dir: {error}"));
        let mut command = Spawned::command(&binaries.service());
        command
            .arg("--config")
            .arg(role.committed_path())
            .arg("migrate")
            .env("APP__SERVER__HOME_DIR", home.path())
            .env("APP__OOP_HTTP__INTERNAL_AUTH__SECRET", platform_secret)
            .env("APP__LOGGING__DEFAULT__CONSOLE_FORMAT", "json")
            .env(
                REPORTS_DATABASE_VARIABLE,
                ReportsDatabase::config_dsn_in(home.path()),
            )
            .envs(
                changes
                    .env
                    .iter()
                    .map(|(name, value)| (*name, value.as_str())),
            );
        for name in &changes.unset {
            command.env_remove(name);
        }
        let finished = Spawned::run_to_end("reports-migrate", command, &[platform_secret]).await;
        drop(home);
        finished
    }

    /// The URL of `path` on the service's listener.
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.port.url())
    }

    /// What the process wrote so far.
    pub fn output(&self) -> &Output {
        self.process.output()
    }

    /// The names of the variables the harness set on the process, beyond the
    /// few it inherits from the test.
    pub fn variables(&self) -> &BTreeSet<String> {
        self.process.variables()
    }

    /// The operating system's id of the service process, until it is reaped:
    /// the binary itself, started with no shell in between.
    ///
    /// # Panics
    ///
    /// Panics with the process's output once the process has been reaped
    /// (waited for after it exited): its id is gone then.
    pub fn pid(&self) -> u32 {
        self.process.pid()
    }

    /// Waits until the process logs `message` and returns that line's
    /// `fields`.
    ///
    /// # Panics
    ///
    /// With the process's output if it exits first or does not log it within
    /// the start bound.
    pub async fn wait_for_event(&mut self, message: &str) -> serde_json::Value {
        self.process.wait_for_event(message).await
    }

    /// Waits until the process logs `message` and returns that line's
    /// `fields`, for a wait longer than the start bound.
    ///
    /// # Panics
    ///
    /// With the process's output if it exits first or does not log it before
    /// `deadline`.
    pub async fn wait_for_event_by(
        &mut self,
        message: &str,
        deadline: tokio::time::Instant,
    ) -> serde_json::Value {
        self.process.wait_for_event_by(message, deadline).await
    }

    /// Waits until the process has logged `message` `count` times and returns
    /// the `fields` of every line that logs it so far, in the order logged.
    ///
    /// # Panics
    ///
    /// With the process's output if it exits first or logs `message` fewer
    /// than `count` times before `deadline`.
    pub async fn wait_for_events_by(
        &mut self,
        message: &str,
        count: usize,
        deadline: tokio::time::Instant,
    ) -> Vec<serde_json::Value> {
        self.process
            .wait_for_events_by(message, count, deadline)
            .await
    }

    /// Waits until `pods` have logged `message` `count` times between them
    /// and returns, per pod, the `fields` of every line that logs it so far,
    /// in the order logged.
    ///
    /// # Panics
    ///
    /// With a pod's output if it exits first, or with each pod's count and
    /// output if the count is not reached before `deadline`.
    pub async fn wait_for_events_across<const N: usize>(
        pods: [&mut Service; N],
        message: &str,
        count: usize,
        deadline: tokio::time::Instant,
    ) -> [Vec<serde_json::Value>; N] {
        Spawned::wait_for_events_across(pods.map(|pod| &mut pod.process), message, count, deadline)
            .await
    }

    /// Kills the process, waits until it exited and both its pipes closed,
    /// then removes its home directory, and returns how it finished. Once it
    /// returns, no file the process held is open, so a test may write a
    /// [`ReportsDatabase`] it shared.
    ///
    /// # Panics
    ///
    /// As [`Spawned::stop`].
    pub async fn stop(self) -> Finished {
        let Self {
            process,
            _home: home,
            port: _,
        } = self;
        let finished = process.stop().await;
        drop(home);
        finished
    }

    /// Sends the process SIGTERM, waits until it exited and both its pipes
    /// closed, then removes its home directory, and returns how it finished
    /// and the time from just before the signal to its exit.
    ///
    /// # Panics
    ///
    /// As [`Spawned::terminate`].
    pub async fn terminate(self) -> (Finished, Duration) {
        let Self {
            process,
            _home: home,
            port: _,
        } = self;
        let terminated = process.terminate().await;
        drop(home);
        terminated
    }

    fn spawn(
        topology: &Topology<'_>,
        role: Role,
        changes: &Changes,
    ) -> (Spawned, TempDir, LoopbackPort) {
        let home = TempDir::new().unwrap_or_else(|error| panic!("create a home dir: {error}"));
        let port = LoopbackPort::free();
        let committed_path = role.committed_path();
        let committed = std::fs::read_to_string(&committed_path)
            .unwrap_or_else(|error| panic!("read {}: {error}", committed_path.display()));
        let targets = CopyTargets {
            idp: topology.idp,
            flight_control: topology.bases.flight_control(),
            policy: PolicyEndpoint::Running(topology.policy),
            broker: topology.broker,
        };
        let copy = Self::pointed_at(&committed, &targets, home.path(), changes);
        let config_path = home.path().join("service.yaml");
        std::fs::write(&config_path, copy)
            .unwrap_or_else(|error| panic!("write {}: {error}", config_path.display()));
        let mut command = Spawned::command(&topology.binaries.service());
        command
            .arg("--config")
            .arg(&config_path)
            .arg("run")
            .env("APP__SERVER__HOME_DIR", home.path())
            .env("APP__OOP_HTTP__LISTEN_ADDR", port.address())
            .env("APP__OOP_HTTP__ADVERTISE_URI", port.url())
            .env("APP__OOP_HTTP__ALLOW_LOOPBACK_ADVERTISE", "true")
            .env(
                "APP__OOP_HTTP__INTERNAL_AUTH__SECRET",
                topology.platform_secret,
            )
            .env("APP__LOGGING__DEFAULT__CONSOLE_FORMAT", "json")
            .env(
                "TOOLKIT_DIRECTORY_ENDPOINT",
                topology.bases.flight_control().directory_endpoint(),
            )
            .env(
                REPORTS_DATABASE_VARIABLE,
                ReportsDatabase::config_dsn_in(home.path()),
            );
        if role == Role::Worker {
            command.env(REPLICA_ID_VARIABLE, WORKER_REPLICA_ID);
        }
        command.envs(
            changes
                .env
                .iter()
                .map(|(name, value)| (*name, value.as_str())),
        );
        let [secret_a, secret_b] = topology.worker_secrets;
        let mut secrets = vec![topology.platform_secret];
        if role == Role::Worker {
            command
                .env("WORKER_A_CLIENT_SECRET", secret_a)
                .env("WORKER_B_CLIENT_SECRET", secret_b);
            secrets.extend([secret_a, secret_b]);
        }
        for name in &changes.unset {
            command.env_remove(name);
        }
        let process = Spawned::spawn(role.process_name(), command, &secrets);
        (process, home, port)
    }

    /// `committed` pointed at `targets` (the CA bundle written into `home`),
    /// with `changes`' line edits, asserting the expected count of each
    /// replaced line and no other change. A policy endpoint or a `broker_url`
    /// kept as committed is still found, and counted, but left as it is.
    fn pointed_at(
        committed: &str,
        targets: &CopyTargets<'_>,
        home: &Path,
        changes: &Changes,
    ) -> String {
        let issuer = format!("\"{}\"", targets.idp.issuer());
        let ca_bundle = targets.idp.write_ca_bundle(home);
        let ca_paths = format!("[\"{}\"]", ca_bundle.display());
        let flight_control = format!("\"{}\"", targets.flight_control.url(""));
        let policy = match targets.policy {
            PolicyEndpoint::Running(policy) => format!("\"{}\"", policy.url("")),
            PolicyEndpoint::Committed => POLICY_ENDPOINT.to_owned(),
        };
        let broker_url = match targets.broker {
            BrokerEndpoint::Running(broker) => format!("\"{}\"", broker.url("")),
            BrokerEndpoint::Committed => BROKER_URL.to_owned(),
        };
        // Lines replaced per anchor: flight-control endpoint, policy endpoint,
        // issuer, discovery_url, CA paths, token issuer, token issuer CA paths,
        // broker_url.
        let mut counts = [0_usize; 8];
        let mut edited = vec![0_usize; changes.line_edits.len()];
        let replaced: Vec<String> = committed
            .lines()
            .map(|line| {
                let keyed = [
                    (ISSUER_KEY, &issuer),
                    (DISCOVERY_KEY, &issuer),
                    (CA_PATHS_KEY, &ca_paths),
                    (TOKEN_ISSUER_KEY, &issuer),
                    (TOKEN_ISSUER_CA_PATHS_KEY, &ca_paths),
                    (BROKER_URL_KEY, &broker_url),
                ]
                .into_iter()
                .enumerate()
                .find_map(|(index, (key, value))| {
                    Self::with_value(line, key, value).map(|new| (index, new))
                });
                if line.contains(FLIGHT_CONTROL_ENDPOINT) {
                    counts[0] += 1;
                    line.replace(FLIGHT_CONTROL_ENDPOINT, &flight_control)
                } else if line.contains(POLICY_ENDPOINT) {
                    counts[1] += 1;
                    line.replace(POLICY_ENDPOINT, &policy)
                } else if let Some((index, new)) = keyed {
                    counts[2 + index] += 1;
                    new
                } else if let Some(index) = changes
                    .line_edits
                    .iter()
                    .position(|edit| line.starts_with(edit.line_start))
                {
                    edited[index] += 1;
                    changes.line_edits[index].replacement.clone()
                } else {
                    line.to_owned()
                }
            })
            .collect();
        assert_eq!(
            (counts, edited.clone()),
            (
                [
                    FLIGHT_CONTROL_ENDPOINTS,
                    POLICY_ENDPOINTS,
                    1,
                    DISCOVERY_LINES,
                    1,
                    1,
                    1,
                    1
                ],
                vec![1; changes.line_edits.len()]
            ),
            "lines replaced per anchor (flight-control endpoint, policy endpoint, issuer, \
             discovery_url, CA paths, token issuer, token issuer CA paths, broker_url) and \
             per line edit"
        );
        let kept_policy = match targets.policy {
            PolicyEndpoint::Running(_) => 0,
            PolicyEndpoint::Committed => counts[1],
        };
        let kept_broker = match targets.broker {
            BrokerEndpoint::Running(_) => 0,
            BrokerEndpoint::Committed => counts[7],
        };
        let kept = kept_policy + kept_broker;
        let differing = committed
            .lines()
            .zip(&replaced)
            .filter(|(before, after)| before != after)
            .count();
        assert_eq!(
            differing,
            counts.iter().sum::<usize>() + edited.len() - kept,
            "the copy must change only the replaced lines"
        );
        let mut copy = replaced.join("\n");
        copy.push('\n');
        copy
    }

    /// `line` with the value after `key` replaced by `value`, when `line` is
    /// `key` after its indentation; `None` for any other line.
    fn with_value(line: &str, key: &str, value: &str) -> Option<String> {
        let indent = line.len() - line.trim_start().len();
        line[indent..]
            .starts_with(key)
            .then(|| format!("{}{key}{value}", &line[..indent]))
    }
}

/// Proof that the service's `publish-gts` job exited 0 after the broker's job,
/// so flight-control's registry holds the example's contract.
///
/// Only [`Self::publish`] makes one, and it takes the [`EventBases`] proof, so
/// the contract is published after the event base types it derives from.
pub struct Contract<'a> {
    bases: &'a EventBases<'a>,
    job: Finished,
}

impl std::fmt::Debug for Contract<'_> {
    /// Names the registry and the job's exit status, never a line it wrote.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Contract")
            .field("registry", &self.bases.flight_control().url(""))
            .field("status", &self.job.status)
            .finish()
    }
}

impl<'a> Contract<'a> {
    /// Runs the service's `publish-gts` job against the flight-control of
    /// `bases` with the platform `secret` ([`Service::publish_gts`]) and
    /// asserts it exited 0.
    ///
    /// # Panics
    ///
    /// As [`Service::publish_gts`]; with the job's output if it exits non-zero.
    pub async fn publish(
        binaries: &Binaries,
        idp: &TestIdp,
        bases: &'a EventBases<'a>,
        secret: &str,
    ) -> Self {
        let job = Service::publish_gts(binaries, idp, bases, secret).await;
        assert_eq!(
            job.status.code(),
            Some(0),
            "the service's publish-gts failed; its output:\n{}",
            job.output.text()
        );
        Self { bases, job }
    }

    /// What the job wrote.
    pub fn output(&self) -> &Output {
        &self.job.output
    }

    /// The names of the variables the harness set on the job, beyond the few
    /// it inherits from the test.
    pub fn variables(&self) -> &BTreeSet<String> {
        &self.job.variables
    }

    /// The flight-control whose registry the job published to.
    pub fn flight_control(&self) -> &'a FlightControl {
        self.bases.flight_control()
    }
}
