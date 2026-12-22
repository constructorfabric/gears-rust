//! The stock event broker run as a one-shot command and as a server, its
//! configuration file, and the proof that it published the event base types,
//! behind [`super`].

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use event_broker_expense_reports_test_idp::TestIdp;
use tempfile::TempDir;

use super::binaries::Binaries;
use super::flight_control::FlightControl;
use super::policy::Policy;
use super::process::{Finished, LoopbackPort, Output, START_BOUND, Spawned};
use super::secrets::PLATFORM_SECRET;
use super::service::Contract;

/// The value of each static `endpoint:` of the committed `event-broker.yaml`
/// that names flight-control's api-gateway: the registry of event-broker,
/// authn-resolver and the OIDC plugin.
const FLIGHT_CONTROL_ENDPOINT: &str = "\"http://flight-control:8087\"";

/// How many lines of the committed file hold [`FLIGHT_CONTROL_ENDPOINT`].
const FLIGHT_CONTROL_ENDPOINTS: usize = 3;

/// The value of the static `endpoint:` that names the policy process, the
/// broker's PDP, on exactly one line: kept as committed for `publish-gts`,
/// which never calls it, and pointed at the running policy for `run`.
const POLICY_ENDPOINT: &str = "\"http://policy:8082\"";

/// The remote cluster's endpoint, on exactly one line, kept as committed:
/// `publish-gts` never calls it, and `run` coordinates in memory, so the
/// cluster SDK reads it but never dials it.
const CLUSTER_ENDPOINT: &str = "\"http://cluster:9090\"";

/// The process cluster's mode as committed.
const REMOTE_CLUSTER: &str = "mode: remote";

/// The process cluster's mode in the copy `run` gets: the cluster in the
/// broker's own process.
const MEMORY_CLUSTER: &str = "mode: memory";

/// The gear database's engine as committed: Postgres, whose server the lane
/// does not run; `run` gets SQLite instead.
const POSTGRES_DB_ENGINE: &str = "      engine: postgres";

/// The gear database's engine in the copy `run` gets.
const SQLITE_DB_ENGINE: &str = "      engine: sqlite";

/// The gear database's `host` line as committed, replaced by the SQLite
/// `path`: the file [`Self::state_db_in`] names.
const POSTGRES_DB_HOST: &str = "      host: postgres";

/// The gear database's `port` line as committed, `null` in the copy `run`
/// gets: a server field, and the SQLite engine refuses any of
/// `host`/`port`/`user`/`password`/`dbname` next to its `path`
/// (libs/toolkit-db/src/options.rs).
const POSTGRES_DB_PORT: &str = "      port: 5432";

/// The gear database's `user` line as committed, `null` in the copy `run`
/// gets: a server field the SQLite engine refuses (see
/// [`POSTGRES_DB_PORT`]).
const POSTGRES_DB_USER: &str = "      user: event_broker";

/// The gear database's `dbname` line as committed, `null` in the copy `run`
/// gets: a server field the SQLite engine refuses (see
/// [`POSTGRES_DB_PORT`]).
const POSTGRES_DB_DBNAME: &str = "      dbname: event_broker";

/// The gear database's password line as committed: it names an environment
/// variable the lane does not set. `null` instead, so the `${...}` expansion
/// never reaches the SQLite connection, which uses no password.
const POSTGRES_DB_PASSWORD: &str = "      password: \"${EVENT_BROKER_DB_PASSWORD}\"";

/// The event log's backend type as committed: the Postgres backend plugin.
const POSTGRES_BACKEND_TYPE: &str =
    "\"gts.cf.core.events.backend.v1~cf.core.backend.postgres.v1~\"";

/// The event log's backend type in the copy `run` gets: the SQLite backend
/// plugin, the log a file under the home directory.
const SQLITE_BACKEND_TYPE: &str = "\"gts.cf.core.events.backend.v1~cf.core.backend.sqlite.v1~\"";

/// The event log's backend `url` as committed, the Postgres database of the
/// event log, replaced by the SQLite backend's `path`: the file
/// [`Self::event_log_in`] names.
const POSTGRES_BACKEND_URL: &str =
    "url: \"postgres://event_broker:${EVENT_BROKER_DB_PASSWORD}@postgres:5432/event_broker_log\"";

/// The OIDC plugin's trusted issuer, found by its key after the indentation.
const ISSUER_KEY: &str = "- issuer: ";

/// The two `discovery_url` lines: the trusted issuer's and `s2s_oauth`'s.
const DISCOVERY_KEY: &str = "discovery_url: ";

/// How many lines of the committed file start with [`DISCOVERY_KEY`].
const DISCOVERY_LINES: usize = 2;

/// The OIDC plugin's CA bundle list.
const CA_PATHS_KEY: &str = "custom_ca_certificate_paths: ";

/// The OIDC plugin's clock-skew leeway on `exp` and `nbf`, found by its key
/// with its committed value: one line of the committed file.
const CLOCK_SKEW_LEEWAY_LINE: &str = "clock_skew_leeway: 60s";

/// The leeway [`CLOCK_SKEW_LEEWAY_LINE`] commits.
const COMMITTED_CLOCK_SKEW_LEEWAY: Duration = Duration::from_secs(60);

/// The entry of the topic type every topic of the example derives from, as
/// committed: one line of the committed file, with no retention of its own.
const TOPIC_TYPE_ENTRY_LINE: &str = "\"gts.cf.core.events.topic.v1~\": {}";

/// The line the broker logs once its ingest outbox is installed, which is
/// what the storage half of its own readiness check waits for.
const OUTBOX_STARTED: &str = "ingest outbox pipeline started";

/// The gear a `/health` report names for the broker's own readiness check.
const READINESS_GEAR: &str = "event-broker";

/// The name a `/health` report gives the broker's own readiness check.
const READINESS_CHECK: &str = "event-broker-readiness";

/// Which command a copy of the committed file is written for.
#[derive(Debug, Clone, Copy)]
enum Command<'a> {
    /// `publish-gts`, which calls neither the PDP nor the cluster.
    PublishGts,
    /// `run`, whose PDP is this running policy, whose OIDC plugin accepts
    /// a token this long past its `exp`, and whose topics keep each event this
    /// long when a retention is set.
    Run {
        policy: &'a Policy,
        clock_skew_leeway: Duration,
        topic_retention: Option<Duration>,
    },
}

/// The stock `cf-gears-event-broker-server` run as a one-shot command.
///
/// `publish-gts` runs with a copy of the committed
/// `examples/event-broker-expense-reports/deploy/compose/config/event-broker.yaml` in its
/// home directory, in which exactly these lines differ (asserted each time the
/// copy is written): each static `endpoint:` that names flight-control points
/// at its api-gateway, and the OIDC plugin's `issuer`, both `discovery_url`
/// lines and `custom_ca_certificate_paths` name the `TestIdp`. The PDP's and
/// the cluster's endpoints stay as committed. Through the `APP__` environment
/// layer it gets its home directory, the platform secret and JSON console
/// logs.
#[derive(Debug)]
pub struct Broker;

impl Broker {
    /// Runs `cf-gears-event-broker-server --config <copy> publish-gts
    /// --registry <flight-control's api-gateway>` with the platform `secret`
    /// to its end, whatever its exit status.
    ///
    /// # Panics
    ///
    /// Panics if a file cannot be written or the copy changes other lines,
    /// or with the process's output if it does not end within the start bound.
    pub async fn publish_gts(
        binaries: &Binaries,
        idp: &TestIdp,
        flight_control: &FlightControl,
        secret: &str,
    ) -> Finished {
        let home = TempDir::new().unwrap_or_else(|error| panic!("create a home dir: {error}"));
        let committed = std::fs::read_to_string(Self::committed_path())
            .unwrap_or_else(|error| panic!("read the committed event-broker.yaml: {error}"));
        let copy = Self::pointed_at(
            &committed,
            idp,
            home.path(),
            &flight_control.url(""),
            Command::PublishGts,
        );
        let config_path = home.path().join("event-broker.yaml");
        std::fs::write(&config_path, copy)
            .unwrap_or_else(|error| panic!("write {}: {error}", config_path.display()));
        let mut command = Spawned::command(&binaries.broker());
        command
            .arg("--config")
            .arg(&config_path)
            .arg("publish-gts")
            .arg("--registry")
            .arg(flight_control.url(""))
            .env("APP__SERVER__HOME_DIR", home.path())
            .env("APP__OOP_HTTP__INTERNAL_AUTH__SECRET", secret)
            .env("APP__LOGGING__DEFAULT__CONSOLE_FORMAT", "json");
        let finished = Spawned::run_to_end("event-broker publish-gts", command, &[secret]).await;
        drop(home);
        finished
    }

    /// Runs `cf-gears-event-broker-server --config <committed file> check`
    /// with only two values set: the platform secret as
    /// `APP__OOP_HTTP__INTERNAL_AUTH__SECRET`, which every load of the file
    /// needs, and `HOME`, a `TempDir`, so the stock `~/...` home directory the
    /// load creates lands there.
    ///
    /// # Panics
    ///
    /// Panics if the process cannot start or does not end within the start
    /// bound.
    pub async fn check_committed(binaries: &Binaries, secret: &str) -> Finished {
        let home = TempDir::new().unwrap_or_else(|error| panic!("create a home dir: {error}"));
        let mut command = Spawned::command(&binaries.broker());
        command
            .arg("--config")
            .arg(Self::committed_path())
            .arg("check")
            .env("HOME", home.path())
            .env("APP__OOP_HTTP__INTERNAL_AUTH__SECRET", secret);
        let finished = Spawned::run_to_end("event-broker check", command, &[secret]).await;
        drop(home);
        finished
    }

    /// The version `cf-gears-event-broker-server --version` prints. A release
    /// moves it, so a test compares with this and never with a literal.
    ///
    /// # Panics
    ///
    /// Panics if the process cannot start, does not end within the start
    /// bound, fails, or prints anything but its name and version.
    pub async fn version(binaries: &Binaries) -> String {
        let mut command = Spawned::command(&binaries.broker());
        command.arg("--version");
        let finished = Spawned::run_to_end("event-broker --version", command, &[]).await;
        let text = finished.output.text();
        assert!(finished.status.success(), "{}: {text}", finished.status);
        let Some(version) = text.strip_prefix("cf-gears-event-broker-server ") else {
            panic!("--version prints the name and the version: {text}");
        };
        version.to_owned()
    }

    /// The committed file:
    /// `examples/event-broker-expense-reports/deploy/compose/config/event-broker.yaml`.
    fn committed_path() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/compose/config/event-broker.yaml")
    }

    /// `committed` pointed at `registry` and the `TestIdp` (the CA bundle
    /// written into `home`) for `command`, asserting the expected count of
    /// each replaced line, each kept endpoint once, and no other change. For
    /// `run` the PDP endpoint also names the running policy, the cluster runs
    /// in memory and the gear database and the event log are SQLite files
    /// under `home` ([`Self::state_db_in`], [`Self::event_log_in`]); the OIDC
    /// plugin's `clock_skew_leeway` changes only when the leeway is not the
    /// committed 60 s, and the topic type entry ([`TOPIC_TYPE_ENTRY_LINE`])
    /// only when a retention is set.
    fn pointed_at(
        committed: &str,
        idp: &TestIdp,
        home: &Path,
        registry: &str,
        command: Command<'_>,
    ) -> String {
        let issuer = format!("\"{}\"", idp.issuer());
        let ca_bundle = idp.write_ca_bundle(home);
        let ca_paths = format!("[\"{}\"]", ca_bundle.display());
        let registry = format!("\"{registry}\"");
        // The lines only `run` replaces, as (the text found, its replacement),
        // and the endpoints the copy keeps as committed.
        let (run_edits, kept) = match command {
            Command::PublishGts => (Vec::new(), vec![POLICY_ENDPOINT, CLUSTER_ENDPOINT]),
            Command::Run {
                policy,
                clock_skew_leeway,
                topic_retention,
            } => {
                let event_log = Self::event_log_in(home);
                let state_db = Self::state_db_in(home);
                let mut run_edits = vec![
                    (POLICY_ENDPOINT, format!("\"{}\"", policy.url(""))),
                    (REMOTE_CLUSTER, MEMORY_CLUSTER.to_owned()),
                    (POSTGRES_DB_ENGINE, SQLITE_DB_ENGINE.to_owned()),
                    (
                        POSTGRES_DB_HOST,
                        format!("      path: \"{}\"", state_db.display()),
                    ),
                    (POSTGRES_DB_PORT, "      port: null".to_owned()),
                    (POSTGRES_DB_USER, "      user: null".to_owned()),
                    (POSTGRES_DB_DBNAME, "      dbname: null".to_owned()),
                    (POSTGRES_DB_PASSWORD, "      password: null".to_owned()),
                    (POSTGRES_BACKEND_TYPE, SQLITE_BACKEND_TYPE.to_owned()),
                    (
                        POSTGRES_BACKEND_URL,
                        format!("path: \"{}\"", event_log.display()),
                    ),
                ];
                if clock_skew_leeway != COMMITTED_CLOCK_SKEW_LEEWAY {
                    // The format below keeps only the whole seconds, so a
                    // sub-second part is asserted away, never truncated.
                    assert!(
                        clock_skew_leeway.subsec_nanos() == 0,
                        "the clock-skew leeway is whole seconds, got {clock_skew_leeway:?}"
                    );
                    run_edits.push((
                        CLOCK_SKEW_LEEWAY_LINE,
                        format!("clock_skew_leeway: {}s", clock_skew_leeway.as_secs()),
                    ));
                }
                if let Some(duration) = topic_retention {
                    run_edits.push((
                        TOPIC_TYPE_ENTRY_LINE,
                        TOPIC_TYPE_ENTRY_LINE.replace(
                            "{}",
                            &format!("{{ retention: {{ duration: {}s }} }}", duration.as_secs()),
                        ),
                    ));
                }
                (run_edits, vec![CLUSTER_ENDPOINT])
            }
        };
        // Lines replaced per anchor: flight-control endpoint, issuer,
        // discovery_url, CA paths; then per `run` edit.
        let mut counts = [0_usize; 4];
        let mut edited = vec![0_usize; run_edits.len()];
        let replaced: Vec<String> = committed
            .lines()
            .map(|line| {
                let keyed = [
                    (ISSUER_KEY, &issuer),
                    (DISCOVERY_KEY, &issuer),
                    (CA_PATHS_KEY, &ca_paths),
                ]
                .into_iter()
                .enumerate()
                .find_map(|(index, (key, value))| {
                    Self::with_value(line, key, value).map(|new| (index, new))
                });
                if line.contains(FLIGHT_CONTROL_ENDPOINT) {
                    counts[0] += 1;
                    line.replace(FLIGHT_CONTROL_ENDPOINT, &registry)
                } else if let Some((index, new)) = keyed {
                    counts[1 + index] += 1;
                    new
                } else if let Some(index) =
                    run_edits.iter().position(|(found, _)| line.contains(found))
                {
                    edited[index] += 1;
                    let (found, replacement) = &run_edits[index];
                    line.replace(found, replacement)
                } else {
                    line.to_owned()
                }
            })
            .collect();
        assert_eq!(
            (counts, edited.clone()),
            (
                [FLIGHT_CONTROL_ENDPOINTS, 1, DISCOVERY_LINES, 1],
                vec![1; run_edits.len()]
            ),
            "lines replaced per anchor (flight-control endpoint, issuer, discovery_url, CA paths) \
             and per run edit (PDP endpoint, cluster mode, the state database block, the event log, \
             clock-skew leeway when set, topic retention when set)"
        );
        let kept_lines: Vec<usize> = kept
            .iter()
            .map(|endpoint| {
                replaced
                    .iter()
                    .filter(|line| line.contains(endpoint))
                    .count()
            })
            .collect();
        assert_eq!(
            kept_lines,
            vec![1; kept.len()],
            "lines kept per endpoint {kept:?}"
        );
        let differing = committed
            .lines()
            .zip(&replaced)
            .filter(|(before, after)| before != after)
            .count();
        assert_eq!(
            differing,
            counts.iter().sum::<usize>() + edited.iter().sum::<usize>(),
            "the copy must change only the replaced lines"
        );
        let mut copy = replaced.join("\n");
        copy.push('\n');
        copy
    }

    /// The event log's file under the broker's home directory `home`: the
    /// `path` the copy for `run` gives the SQLite backend.
    fn event_log_in(home: &Path) -> PathBuf {
        home.join("event-broker").join("events.db")
    }

    /// The gear database's file under the broker's home directory `home`:
    /// the `path` the copy for `run` gives the gear's SQLite database. The
    /// gear's database opens before its event log backend and creates the
    /// directory both files live in.
    fn state_db_in(home: &Path) -> PathBuf {
        home.join("event-broker").join("state.db")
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

/// Proof that the broker's `publish-gts` job exited 0 against one
/// flight-control, so its registry holds the event base types every event
/// type of the example derives from.
///
/// Only [`Self::publish`] makes one, and a service's
/// [`Topology`](super::Topology) reaches flight-control only through one, so
/// no service starts before the job.
pub struct EventBases<'a> {
    flight_control: &'a FlightControl,
    job: Finished,
}

impl std::fmt::Debug for EventBases<'_> {
    /// Names the registry and the job's exit status, never a line it wrote.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventBases")
            .field("registry", &self.flight_control.url(""))
            .field("status", &self.job.status)
            .finish()
    }
}

impl<'a> EventBases<'a> {
    /// Runs the broker's `publish-gts` job against `flight_control` with the
    /// platform `secret` ([`Broker::publish_gts`]) and asserts it exited 0.
    ///
    /// # Panics
    ///
    /// As [`Broker::publish_gts`]; with the job's output if it exits non-zero.
    pub async fn publish(
        binaries: &Binaries,
        idp: &TestIdp,
        flight_control: &'a FlightControl,
        secret: &str,
    ) -> Self {
        let job = Broker::publish_gts(binaries, idp, flight_control, secret).await;
        assert_eq!(
            job.status.code(),
            Some(0),
            "the broker's publish-gts failed; its output:\n{}",
            job.output.text()
        );
        Self {
            flight_control,
            job,
        }
    }

    /// What the job wrote.
    pub fn output(&self) -> &Output {
        &self.job.output
    }

    /// The flight-control whose registry the job published to.
    pub fn flight_control(&self) -> &'a FlightControl {
        self.flight_control
    }
}

/// The processes the broker's `run` starts against, the platform secret the
/// harness hands it, its OIDC plugin's clock-skew leeway and how long its
/// topics keep their events.
#[derive(Clone, Copy)]
pub struct BrokerTopology<'a> {
    pub binaries: &'a Binaries,
    pub idp: &'a TestIdp,
    /// Flight-control, reached only through the proof that the service's job
    /// published the contract to its registry after the event base types: the
    /// broker's start-up load reads the contract, so the broker never starts
    /// before the job.
    pub contract: &'a Contract<'a>,
    /// The broker's PDP, running before the broker starts.
    pub policy: &'a Policy,
    pub platform_secret: &'a str,
    /// How long past a token's `exp` the broker's OIDC plugin still accepts
    /// it, in whole seconds: its `clock_skew_leeway`.
    pub clock_skew_leeway: Duration,
    /// How long the broker keeps each event of a topic of the example's
    /// topic type, in whole seconds from the event's storage time: the topic
    /// type entry's `retention.duration`. `None` keeps the committed entry,
    /// which states no retention.
    pub topic_retention: Option<Duration>,
}

impl<'a> BrokerTopology<'a> {
    /// The topology with the tests' platform secret ([`PLATFORM_SECRET`]),
    /// the committed clock-skew leeway, 60 s, and the committed retention
    /// (`topic_retention` `None`), after the service's job published the
    /// contract and with the policy running. A test that needs another
    /// secret sets `platform_secret` over it; a test that needs another
    /// leeway sets `clock_skew_leeway` over it; a test that needs its events
    /// removed sooner sets `topic_retention` over it.
    pub fn new(
        binaries: &'a Binaries,
        idp: &'a TestIdp,
        contract: &'a Contract<'a>,
        policy: &'a Policy,
    ) -> Self {
        Self {
            binaries,
            idp,
            contract,
            policy,
            platform_secret: PLATFORM_SECRET,
            clock_skew_leeway: COMMITTED_CLOCK_SKEW_LEEWAY,
            topic_retention: None,
        }
    }
}

impl std::fmt::Debug for BrokerTopology<'_> {
    /// Names the processes, the leeway and the retention, never the secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrokerTopology")
            .field("binaries", self.binaries)
            .field("idp", &self.idp.issuer())
            .field("contract", self.contract)
            .field("policy", &self.policy.url(""))
            .field("clock_skew_leeway", &self.clock_skew_leeway)
            .field("topic_retention", &self.topic_retention)
            .finish_non_exhaustive()
    }
}

/// The stock broker serving on loopback with the committed configuration
/// pointed at the test's processes: `cf-gears-event-broker-server run`,
/// killed when dropped.
///
/// It runs with a copy of the committed
/// `examples/event-broker-expense-reports/deploy/compose/config/event-broker.yaml` in its
/// home directory, in which exactly these lines differ (asserted each time the
/// copy is written): the lines `publish-gts` gets ([`Broker`]), and the PDP's
/// static `endpoint:` points at the running policy, the process cluster's
/// `mode` is `memory`, the gear database and the event log are SQLite files
/// under the home directory, the OIDC plugin's `clock_skew_leeway` is the
/// topology's when that is not the committed 60 s, and the topic type entry
/// carries the topology's retention when one is set. The cluster's endpoint
/// stays as committed. Through the `APP__` environment layer it gets its home
/// directory, a free loopback listen and advertise address (a loopback
/// advertise address allowed), the platform secret and JSON console logs;
/// the Directory's endpoint comes as `TOOLKIT_DIRECTORY_ENDPOINT`.
///
/// It can be stopped and started again in place ([`Self::stop_keeping_home`],
/// [`StoppedBroker::restart`]): the same home directory, with its databases
/// and event log, the same port and one output across the runs. Or it can be
/// started again on the same port and output with a new, empty home
/// directory ([`StoppedBroker::restart_on_an_empty_home`]), as a broker that
/// lost its data.
#[derive(Debug)]
pub struct RunningBroker {
    // Declared first, so the process is killed before its directory goes.
    process: Spawned,
    home: TempDir,
    port: LoopbackPort,
    /// How many processes wrote into this output, this one included.
    runs: usize,
}

impl RunningBroker {
    /// Starts the broker against `topology` and waits until it is ready
    /// ([`Self::wait_until_ready`]) within [`START_BOUND`] of its start.
    ///
    /// # Panics
    ///
    /// Panics if a file cannot be written or the copy changes other lines,
    /// or with the process's output if it exits or is not ready within the
    /// start bound.
    pub async fn start(topology: &BrokerTopology<'_>) -> Self {
        let deadline = tokio::time::Instant::now() + START_BOUND;
        let mut broker = Self::launch(topology);
        broker.wait_until_ready(deadline).await;
        broker
    }

    /// Waits until the broker is ready, before `deadline`: it answers
    /// `/readyz` 200, has logged [`OUTBOX_STARTED`] once per run in its home
    /// directory, and answers `/health` 200 with a report holding its own
    /// readiness check.
    ///
    /// `/readyz` answers 200 only after the broker's own readiness check
    /// passed. The toolkit registers the check before it marks startup
    /// complete (`libs/toolkit/src/runtime/oop_serve.rs:1176`), and a
    /// healthcheck report, cached for 2 s or not, covers every check
    /// registered by then (`libs/toolkit/src/healthcheck.rs:259-295`). That
    /// check passes once the ingest outbox is installed and the cluster
    /// requirements are met
    /// (`gears/system/event-broker/event-broker/src/module.rs:466-498`). The
    /// outbox is installed after the specification load and the cluster
    /// wiring, and [`OUTBOX_STARTED`] follows it
    /// (`gears/system/event-broker/event-broker/src/module.rs:572`, `:584`,
    /// `:587`, `:912`), but that line proves only the storage half. `/health`
    /// (`libs/toolkit/src/runtime/oop_serve.rs:438`) names the checks its
    /// report holds, so its 200 with the broker's check among them shows
    /// directly that the whole check, the cluster half included, was
    /// registered and passed. So once this returns, the broker has loaded the
    /// specifications it serves, installed its outbox and met its cluster
    /// requirements.
    ///
    /// # Panics
    ///
    /// Panics with the process's output if it exits, or is not ready before
    /// `deadline`.
    pub async fn wait_until_ready(&mut self, deadline: tokio::time::Instant) {
        let readyz = self.url("/readyz");
        self.process.wait_until_ready_by(&readyz, deadline).await;
        self.process
            .wait_for_events_by(OUTBOX_STARTED, self.runs, deadline)
            .await;
        let health = self.url("/health");
        self.process
            .wait_until_reported(&health, READINESS_GEAR, READINESS_CHECK, deadline)
            .await;
        assert!(
            tokio::time::Instant::now() < deadline,
            "event-broker was not ready within {START_BOUND:?}; its output:\n{}",
            self.output().text()
        );
    }

    /// Waits until the broker's listener answers `/healthz` 200, before
    /// `deadline`; the broker need not be ready.
    ///
    /// # Panics
    ///
    /// Panics with the process's output if it exits, or does not answer
    /// before `deadline`.
    pub async fn wait_until_listening(&mut self, deadline: tokio::time::Instant) {
        let healthz = self.url("/healthz");
        self.process.wait_until_ready_by(&healthz, deadline).await;
    }

    /// Checks that the broker's process still runs.
    ///
    /// # Panics
    ///
    /// Panics with the process's output if it has exited.
    pub fn assert_running(&mut self) {
        self.process.assert_running();
    }

    /// Starts the broker against `topology` and waits for it to exit,
    /// polling `/readyz` meanwhile.
    ///
    /// # Panics
    ///
    /// As [`Self::start`] for the setup; with the process's output if it
    /// answers `/readyz` 200, or has not exited within the start bound.
    pub async fn run_to_exit(topology: &BrokerTopology<'_>) -> Finished {
        let Self {
            process,
            home,
            port,
            ..
        } = Self::launch(topology);
        let finished = process
            .wait_for_exit_never_ready(&format!("{}/readyz", port.url()))
            .await;
        drop(home);
        finished
    }

    /// The URL of `path` on the broker's listener.
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.port.url())
    }

    /// What the process wrote so far.
    pub fn output(&self) -> &Output {
        self.process.output()
    }

    /// The broker's event log, the SQLite file under its home directory that
    /// the copy of the committed file names as the backend's `path`. A test
    /// opens it read-only, to read what the broker's sweep did.
    pub fn event_log(&self) -> PathBuf {
        Broker::event_log_in(self.home.path())
    }

    /// The names of the variables the harness set on the process, beyond the
    /// few it inherits from the test.
    pub fn variables(&self) -> &BTreeSet<String> {
        self.process.variables()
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

    /// Starts the broker against `topology` without waiting for it: its
    /// listener, and its readiness, come later ([`Self::wait_until_listening`],
    /// [`Self::wait_until_ready`]).
    ///
    /// # Panics
    ///
    /// Panics if a file cannot be written, the copy changes other lines, or
    /// the process cannot start.
    pub fn launch(topology: &BrokerTopology<'_>) -> Self {
        let home = TempDir::new().unwrap_or_else(|error| panic!("create a home dir: {error}"));
        let port = LoopbackPort::free();
        let command = Self::command(topology, home.path(), port);
        Self {
            process: Spawned::spawn("event-broker", command, &[topology.platform_secret]),
            home,
            port,
            runs: 1,
        }
    }

    /// Kills the process and waits for its exit and its last line, keeping
    /// its home directory, its port and its output for
    /// [`StoppedBroker::restart`].
    ///
    /// # Panics
    ///
    /// With the process's output if it does not exit within the start bound.
    pub async fn stop_keeping_home(self) -> StoppedBroker {
        let Self {
            process,
            home,
            port,
            runs,
        } = self;
        let finished = process.stop().await;
        StoppedBroker {
            home,
            port,
            output: finished.output,
            runs,
        }
    }

    /// `cf-gears-event-broker-server --config <copy> run` on `port`, with the
    /// copy of the committed file pointed at `topology` written into `home`
    /// (over the one an earlier run wrote there).
    ///
    /// # Panics
    ///
    /// Panics if a file cannot be written or the copy changes other lines.
    fn command(
        topology: &BrokerTopology<'_>,
        home: &Path,
        port: LoopbackPort,
    ) -> tokio::process::Command {
        let flight_control = topology.contract.flight_control();
        let committed = std::fs::read_to_string(Broker::committed_path())
            .unwrap_or_else(|error| panic!("read the committed event-broker.yaml: {error}"));
        let copy = Broker::pointed_at(
            &committed,
            topology.idp,
            home,
            &flight_control.url(""),
            Command::Run {
                policy: topology.policy,
                clock_skew_leeway: topology.clock_skew_leeway,
                topic_retention: topology.topic_retention,
            },
        );
        let config_path = home.join("event-broker.yaml");
        std::fs::write(&config_path, copy)
            .unwrap_or_else(|error| panic!("write {}: {error}", config_path.display()));
        let mut command = Spawned::command(&topology.binaries.broker());
        command
            .arg("--config")
            .arg(&config_path)
            .arg("run")
            .env("APP__SERVER__HOME_DIR", home)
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
                flight_control.directory_endpoint(),
            );
        command
    }
}

/// A [`RunningBroker`] whose process was killed and has exited: its home
/// directory, with the configuration copy, the gear's database and the event
/// log, its port and its output, kept for [`Self::restart`]. Dropping it
/// removes the home directory.
#[derive(Debug)]
pub struct StoppedBroker {
    home: TempDir,
    port: LoopbackPort,
    output: Output,
    /// How many processes wrote into `output`.
    runs: usize,
}

impl StoppedBroker {
    /// Starts the broker again in place against `topology`: the command
    /// [`RunningBroker::launch`] runs, on the kept home directory and port,
    /// writing into the kept output; then waits until it is ready
    /// ([`RunningBroker::wait_until_ready`]) within [`START_BOUND`] of the
    /// call.
    ///
    /// # Panics
    ///
    /// As [`RunningBroker::start`]; with the output of every run if the new
    /// process exits (for example, on a port it cannot bind) or is not ready
    /// within the start bound.
    pub async fn restart(self, topology: &BrokerTopology<'_>) -> RunningBroker {
        let deadline = tokio::time::Instant::now() + START_BOUND;
        let command = RunningBroker::command(topology, self.home.path(), self.port);
        let mut broker = RunningBroker {
            process: Spawned::spawn_into("event-broker", command, self.output),
            home: self.home,
            port: self.port,
            runs: self.runs + 1,
        };
        broker.wait_until_ready(deadline).await;
        broker
    }

    /// Starts the broker again against `topology` on the kept port, writing
    /// into the kept output, with a new, empty home directory: no event,
    /// group or subscription of the earlier runs, as a broker that lost its
    /// data. The kept home directory is removed first. What the broker serves
    /// does not live in its home: the topics come from the configuration copy
    /// written into the new home, the event types from flight-control's
    /// registry, so this start is a first start. Then waits until it is ready
    /// ([`RunningBroker::wait_until_ready`]) within [`START_BOUND`] of the
    /// call.
    ///
    /// # Panics
    ///
    /// As [`RunningBroker::start`]; with the output of every run if the new
    /// process exits or is not ready within the start bound.
    pub async fn restart_on_an_empty_home(self, topology: &BrokerTopology<'_>) -> RunningBroker {
        let deadline = tokio::time::Instant::now() + START_BOUND;
        let Self {
            home,
            port,
            output,
            runs,
        } = self;
        drop(home);
        let home = TempDir::new().unwrap_or_else(|error| panic!("create a home dir: {error}"));
        let command = RunningBroker::command(topology, home.path(), port);
        let mut broker = RunningBroker {
            process: Spawned::spawn_into("event-broker", command, output),
            home,
            port,
            runs: runs + 1,
        };
        broker.wait_until_ready(deadline).await;
        broker
    }
}
