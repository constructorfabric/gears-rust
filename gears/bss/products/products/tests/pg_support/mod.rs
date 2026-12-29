//! One Postgres server per test **binary**, one `CREATE DATABASE` per test.
//!
//! # This harness is adopted, not invented
//!
//! It is a port of `gears/bss/pricing/pricing/tests/pg_support/mod.rs`, taken
//! deliberately rather than written fresh: that file is the record of a long
//! sequence of failures this gear would otherwise have to repeat, and every
//! design decision below was paid for there. **The measurements quoted in this
//! doc are the donor's**, cited so a reader can see what a decision rests on;
//! this gear has measured none of them for itself and does not claim to. What
//! changed in the port is named at the end.
//!
//! # Why this exists rather than a container per test
//!
//! The donor's Postgres suites were first written with
//! `Postgres::default().start()` inside every test. That does not scale and it
//! does not merely cost time: its Track P2 measured sporadic
//! `PortNotExposed { port: Tcp(5432) }` panics in whichever tests happened to be
//! starting at the same moment — the daemon reports a container up a beat before
//! its port binding is readable.
//!
//! Under a guard-by-removal discipline a *spurious* red is worse than a slow
//! run. The whole proof is "delete the guard, watch **exactly one** test fail",
//! and a flake is indistinguishable from the second test a removal was not
//! supposed to redden. So the harness itself has to be the least flaky thing in
//! the run.
//!
//! A fresh **database** per test buys the same isolation for a fraction of the
//! cost: every test still gets a virgin schema with no row any other test wrote,
//! so tests may keep reusing one handful of fixed ids.
//!
//! # Why the container is owned by a parked thread
//!
//! `#[tokio::test]` builds one runtime per test and tears it down when that test
//! returns, and a `ContainerAsync` dropped with it takes the server down. A
//! container held only by the *first* test's runtime would therefore be removed
//! the moment that test finished, and every later test would fail against a
//! server that had been deliberately killed.
//!
//! [`server_port`] hands it to a dedicated thread with its own current-thread
//! runtime, which parks on `std::future::pending()` for the life of the process.
//!
//! # The container is **named and reused**, because parking leaks it
//!
//! A parked thread is never joined and a `static` is never dropped, so nothing
//! removes the container when the process exits — and there is no reaper here to
//! do it either: this client removes on `Drop` and starts no Ryuk. Every run of
//! every Postgres binary would therefore leave a live Postgres behind.
//!
//! **That is not a tidiness point.** In one of the donor's working sessions the
//! leak filled the Docker VM's disk, and the next run answered with fifteen
//! `No space left on device` failures spread over one schema suite — fifteen
//! reds that said nothing about any schema. A harness whose own failures are
//! indistinguishable from the guard failures it exists to prove is worse than a
//! slow one.
//!
//! So the container carries a fixed name, [`HARNESS_CONTAINER`], and is
//! **reused**: a binary that finds it already running and answering connects to
//! it rather than starting another. The leak is bounded at exactly one
//! container, forever, instead of one per binary per run.
//!
//! Reuse means the databases accumulate too, so the harness drops the ones
//! previous runs left, at start ([`prune_stale_databases`]).
//!
//! # What decides that a database is stale is the **owning process**, not a
//! connection
//!
//! It used to be the connection: a plain `DROP DATABASE` and never
//! `WITH (FORCE)`, on the argument that one another process is connected to
//! refuses to drop, so a live run's databases are safe. **That argument is
//! false**, and it is written down here because it read as airtight. Nothing in
//! this harness holds a connection between operations: [`Pg`] is
//! `{port, database}` and owns no pool, and [`Pg::applied`] drops the pool it
//! built for the migration chain. Two concurrent `cargo test` invocations — the
//! case this file explicitly claims to hold — could therefore destroy each
//! other's databases mid-run, producing exactly the red that says nothing about
//! any guard that this file exists to eliminate.
//!
//! What replaces it is the process id already in the name. [`next_database`]
//! mints `t_<pid>_<n>`, so every database says which run made it, and
//! [`prunable`] drops one only when that process is **gone from this host** —
//! asked of `ps`, which is a fact about the run rather than about whether it
//! happens to be holding a socket this instant. This run's own databases are not
//! a special case and get no special code: this process is running, so they fail
//! the same test.
//!
//! Every failure mode of the liveness question lands on *keep*: an unparseable
//! name, a `ps` that is missing, a `ps` that answers in a shape this cannot read
//! (calibrated against this very process before anything is dropped), a pid
//! reused by an unrelated process. The cost of keeping is one stale database;
//! the cost of dropping wrongly is a corrupted concurrent run.
//!
//! `WITH (FORCE)` is still never used, now as a second line rather than as the
//! argument.
//!
//! # Contention for the container name is the normal case, not the exotic one
//!
//! The donor's note here began as "`cargo test` runs test *binaries*
//! sequentially, so this gear's suites do not normally contend for the shared
//! server". **The premise was true and the conclusion was not**, because a
//! `cargo nextest` run gives every *test* its own process: it is not binaries in
//! sequence contending never, it is as many processes as the runner has cores,
//! racing for one fixed container name, on every run.
//!
//! That mis-sizing cost the donor a red on 2026-08-19, the first time its tier
//! ever executed in CI: three of 380 failed at 3.03s each on Docker
//! `409 Conflict` for the container name, while the other 377 passed against the
//! container the winner had by then finished booting. The budget in
//! [`start_named`] was five attempts 500ms apart — about 2.5s of waiting — which
//! is less than a cold runner needs to pull the image and let Postgres accept a
//! first connection.
//!
//! What holds now: the reuse path still takes no lock, but a process that loses
//! the race **waits for the winner's container to answer** against a deadline
//! ([`BOOT_BUDGET`]) rather than a fixed attempt count, and the force-remove asks
//! the daemon whether the container is `running` before treating it as a corpse
//! — a booting sibling and a killed run's leftovers are indistinguishable
//! through "does it answer", and removing the former is how one lost race
//! becomes a cascade. The prune still skips every database whose run is alive.
//!
//! # There is **one** Docker channel, because two cannot be kept in agreement
//!
//! The port first carried over the donor's hazard along with its design: the
//! published port, the liveness question and the force-remove shelled out to the
//! `docker` CLI while [`start_named`] went through the testcontainers client. The
//! donor closed that hazard after this port was taken, and the case that cost it
//! is the one this tier then hit for itself: a downstream CI step runs the
//! Postgres tiers in a plain `rust:*-bookworm` image with a Docker *service*,
//! where bollard reaches the daemon over `DOCKER_HOST` and there is no `docker`
//! binary on the path at all.
//!
//! **This one this gear measured for itself.** Every shellout came back as
//! "nothing there", so the first test process created the container and passed,
//! and every later one saw no port and no `running` state, removed nothing, and
//! sat in [`start_named`] on `409 Conflict` for the whole of [`BOOT_BUDGET`]
//! before panicking about Postgres: ninety seconds per test, every `postgres_*`
//! binary after the first red, and the step that runs them grew from minutes to
//! over an hour while saying nothing about any schema.
//!
//! So the liveness question, the published port and the force-remove all go
//! through [`docker_client_instance`] now, the very client `.start()` creates the
//! container with, exactly as the donor's do. "The CLI and the client must agree"
//! is no longer a property that has to hold, because there is no CLI: `ps` is the
//! only subprocess left here and it is asked about processes, not about Docker.
//! `pg_harness.rs` holds that census.
//!
//! One inspect answers *both* halves of the reuse decision — is it running, and
//! on which port — where two invocations answered one each. Two answers read a
//! moment apart can disagree, and this harness's whole reuse decision rests on
//! them agreeing.
//!
//! What a daemon that cannot be **asked** licenses is nothing: [`Named::Unknown`]
//! is a fact about the daemon and not about the container, so it never reaches
//! the force-remove. Neither does a wait that simply runs out of budget: that a
//! container has not answered in ninety seconds is not the same answer as the
//! daemon saying nothing is there, which is why the wait reports
//! [`Awaited::Undecided`] rather than folding both into one "no". Conflating
//! either with "not running" is how a transient error under a dozen concurrent
//! processes would remove a sibling's booting container.
//!
//! **The force-remove names the container, never the name.** Deciding that a
//! container is a corpse and removing it are two calls, and a sibling can take
//! the name between them: it removes the corpse and starts its own container.
//! A removal by name would then destroy that sibling's new server. So a corpse
//! is [`Named::Corpse`] carrying the id its inspect returned, and only that id
//! is removed; a container created since has another id and is untouched. A
//! name the daemon does not know is [`Named::Absent`] and removes nothing: two
//! processes that both see it absent both go on to start, and the one that
//! loses the name waits for the winner's container.
//!
//! # What a suite must still do for itself
//!
//! A `must_be_rejected` helper is deliberately **not** here. Every suite asserts
//! that a refusal is *the one under test* — a bare "some error happened" would
//! pass with the guard it means to prove switched off — and the fragment that
//! makes that assertion sharp differs per suite: a constraint name here, a
//! trigger's literal message there. Hoisting them into one helper means taking
//! the weakest of them, which is how a suite ends up green against a schema that
//! no longer holds.
//!
//! **Anything a test reads out of a server-wide catalog must be narrowed to
//! `current_database()`.** One server carries every test's database at once, so
//! `pg_locks`, `pg_stat_activity` and friends see other tests' backends.
//! [`blocked_backends`] is the live instance of this.
//!
//! # What the port changed
//!
//! Three things, and nothing else:
//!
//! 1. [`HARNESS_CONTAINER`] is this gear's own name. Sharing the donor's one
//!    container would make two gears' runs prune each other's databases and let
//!    either force-remove a container the other was using; the leak stays
//!    bounded at one container *per gear*, which is the same bound.
//! 2. The chain applied by [`Pg::applied`] is this gear's [`Migrator`].
//! 3. The donor's frozen-column census is **not** ported. It has no consumer
//!    here yet, and a census nothing calls is dead code that reads like
//!    coverage. It comes with the suite that needs it, or not at all.

#![allow(
    dead_code,
    reason = "each test binary compiles the whole module and uses part of it"
)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

use bss_products::infra::storage::migrations::Migrator;
use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection, Statement};
use sea_orm_migration::MigratorTrait;
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::testcontainers::bollard::Docker;
use testcontainers_modules::testcontainers::bollard::errors::Error as BollardError;
use testcontainers_modules::testcontainers::bollard::models::{
    ContainerStateStatusEnum, NetworkSettings,
};
use testcontainers_modules::testcontainers::bollard::query_parameters::{
    InspectContainerOptionsBuilder, RemoveContainerOptionsBuilder,
};
use testcontainers_modules::testcontainers::core::client::docker_client_instance;
use testcontainers_modules::testcontainers::core::ports::Ports;
use testcontainers_modules::testcontainers::runners::AsyncRunner;
use testcontainers_modules::testcontainers::{ContainerAsync, ImageExt};
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::{ConnectOpts, Db, connect_db};

/// The image tag every Postgres suite of this gear pins.
///
/// Pinned rather than defaulted so the engine a guard was proved against is a
/// fact of the repository and not of whatever the image's moving tag resolved to
/// on the day. The same tag the donor pins. Below the workspace floor
/// (`test_containers::POSTGRES_TAG`) as pricing's is, and taken through
/// `test_containers::postgres_tagged` so `GEARS_TEST_PG_TAG` still overrides it
/// (`docs/toolkit_unified_system/15_testing_and_ci.md` 4.4).
pub const PG_TAG: &str = "16-alpine";

/// The one container's name — fixed, so a later run finds it instead of
/// starting another. See the module doc for why reuse rather than cleanup, and
/// why this is **this gear's own** name rather than the donor's.
pub const HARNESS_CONTAINER: &str = "bss-products-pg-harness";

/// The mapped port of the one server, resolved on first use.
static SERVER: OnceLock<u16> = OnceLock::new();

/// Names the per-test databases apart. An atomic rather than a uuid, so a
/// failure message points at a database a human can go and look at; the process
/// id is in there too, because the server outlives the process.
static NEXT_DATABASE: AtomicU32 = AtomicU32::new(0);

/// The one server's mapped port; see the module doc for why the container is
/// owned by a parked thread, and why it is named and reused.
pub fn server_port() -> u16 {
    *SERVER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build the container runtime");
            runtime.block_on(async move {
                let (port, _held) = resolve_server().await;
                prune_stale_databases(port).await;
                tx.send(port).expect("report the mapped port");
                // Hold the container - when this process is the one that
                // started it - for the life of the process.
                std::future::pending::<()>().await;
            });
        });
        rx.recv()
            .expect("the container thread must report its port")
    })
}

/// The shared server: the one already running, or a fresh one under the same
/// name.
///
/// The `Option` **is** the ownership. `None` when the server was already there —
/// this process did not start it and must not hold a handle whose `Drop` would
/// remove it out from under a sibling — and `Some` when it did, in which case
/// the parked thread is what keeps it alive.
async fn resolve_server() -> (u16, Option<ContainerAsync<Postgres>>) {
    let docker = daemon().await;
    if let Named::Running(Some(port)) = inspect_named(&docker, HARNESS_CONTAINER).await
        && answers(port).await
    {
        return (port, None);
    }
    // Nothing under our name is answering *yet*. Three cases, and conflating
    // them is what turns one lost race into a cascade: a container a killed run
    // left half-started, a sibling's container still booting Postgres, and a
    // daemon that could not be asked which of those it is. Only the first
    // licenses a force-remove, so wait before reaching for one: `await_answer`
    // returns at once on a corpse or an absent name and keeps asking on the
    // other two.
    match await_answer(&docker, HARNESS_CONTAINER).await {
        Awaited::Answered(port) => return (port, None),
        // Nothing holds the name: start one. A sibling that starts first makes
        // this process's start lose the name, and `start_named` waits for it.
        Awaited::Absent => {}
        // A stopped container holds the name. Remove *that* container, by the id
        // the inspect returned: a sibling may have replaced it since, and its new
        // container has another id.
        Awaited::Corpse(id) => remove_corpse(&docker, &id).await,
        // The budget ran out on something that is *not* a corpse: a sibling
        // still booting past ninety seconds, or a daemon that could not be
        // asked which. Neither licenses a removal — removing the sibling is the
        // cascade this whole path exists to avoid — so give up loudly and name
        // what a human has to go and look at. One red that says Docker beats a
        // green run whose server somebody else was still starting.
        Awaited::Undecided => panic!(
            "the container named {HARNESS_CONTAINER} neither answered within \
             {BOOT_BUDGET:?} nor is a corpse, so it may be a sibling's and is \
             not this process's to remove; if it is wedged, clear it by hand \
             with `docker rm -fv {HARNESS_CONTAINER}`"
        ),
    }
    if let Some(container) = start_named(&docker).await {
        let port = container
            .get_host_port_ipv4(5432)
            .await
            .expect("map the postgres port");
        return (port, Some(container));
    }
    // A sibling binary won the race and started it under our name. It may still
    // be booting, so wait rather than read a port it has not published yet.
    let Awaited::Answered(port) = await_answer(&docker, HARNESS_CONTAINER).await else {
        panic!(
            "the sibling that won the name {HARNESS_CONTAINER} must bring its \
             container up and publish a port"
        )
    };
    (port, None)
}

/// How long a sibling's container gets to finish booting Postgres before this
/// process gives up on it.
///
/// Generous on purpose, and only ever paid in the pathological case: the wait
/// ends the instant the server answers, and ends early if the container stops
/// running. What it has to cover is a cold CI runner pulling the image and
/// initialising a cluster while a dozen sibling processes watch.
const BOOT_BUDGET: std::time::Duration = std::time::Duration::from_secs(90);

/// The Docker client this harness shares with testcontainers, so that every
/// question it asks reaches the daemon its containers are started on. See the
/// module doc on why there is only one channel.
///
/// # Panics
/// When no client can be configured at all — a `DOCKER_HOST` that will not parse,
/// a socket that is not there. That is deterministic and the same for every
/// process of the run, so there is nothing to retry; the panic says Docker, which
/// is the one thing the shellouts this replaced could not.
pub async fn daemon() -> Docker {
    docker_client_instance().await.unwrap_or_else(|e| {
        panic!("configure the docker client testcontainers starts containers with: {e}")
    })
}

/// What the daemon says about a container carrying this harness's name.
///
/// "The daemon could not be asked" is a fact about the daemon, not about the
/// container: see [`Named::Unknown`]. "No such container" and "a stopped one"
/// are kept apart too, because only the second has anything to remove.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Named {
    /// Running or on its way there — `created`, `restarting` — carrying the host
    /// port it publishes for 5432, or `None` while it has published none yet.
    Running(Option<u16>),
    /// No container of that name. Nothing to remove: the start that follows
    /// takes the name, or loses it to a sibling and waits for that sibling.
    Absent,
    /// A container of that name that has stopped — `exited`, `dead`,
    /// `removing`, `paused` — carrying its id. The only answer that licenses a
    /// force-remove, and only of this id: see [`remove_corpse`].
    Corpse(String),
    /// The daemon did not answer the question. It licenses **nothing** — reading
    /// it as "not running" is how one transient error under a dozen concurrent
    /// processes removes a sibling's booting container, and reading it as
    /// "running" would park every process on a container that is not there.
    Unknown,
}

/// Ask the daemon about a container by name, through the client [`start_named`]
/// creates it with.
///
/// Both halves of the reuse decision come out of **one** inspect: whether the
/// container runs, and the port it publishes. Two invocations answering one each
/// is what the CLI shellouts did, and their answers could differ by a moment.
///
/// `created` and `restarting` are **not** corpses. A container holds its name in
/// `created` for the moments between create and start, so a sibling entering
/// [`resolve_server`] in that window would otherwise read the winner's
/// brand-new container as dead and remove it. A state the daemon did not report
/// is not an answer about the container, so it is [`Named::Unknown`].
pub async fn inspect_named(docker: &Docker, name: &str) -> Named {
    let inspected = docker
        .inspect_container(
            name,
            Some(InspectContainerOptionsBuilder::new().size(false).build()),
        )
        .await;
    let info = match inspected {
        Ok(info) => info,
        // A 404 *is* an answer: there is no container under that name.
        Err(BollardError::DockerResponseServerError {
            status_code: 404, ..
        }) => return Named::Absent,
        Err(_) => return Named::Unknown,
    };
    match info.state.and_then(|state| state.status) {
        Some(
            ContainerStateStatusEnum::RUNNING
            | ContainerStateStatusEnum::CREATED
            | ContainerStateStatusEnum::RESTARTING,
        ) => Named::Running(host_port(info.network_settings)),
        None | Some(ContainerStateStatusEnum::EMPTY) => Named::Unknown,
        // A stopped container the daemon gave no id for cannot be removed by
        // id, and a removal by name is what this harness refuses.
        Some(
            ContainerStateStatusEnum::PAUSED
            | ContainerStateStatusEnum::REMOVING
            | ContainerStateStatusEnum::EXITED
            | ContainerStateStatusEnum::DEAD,
        ) => info.id.map_or(Named::Unknown, Named::Corpse),
    }
}

/// Force-remove the corpse with this container id, its anonymous volume with it.
///
/// By the id [`inspect_named`] returned and never by the name: a sibling may have
/// removed the corpse and started its own container under the name since that
/// inspect, and a removal by name would destroy the sibling's new server. That
/// container has another id, so this removes nothing of it.
///
/// The volume too because the leak this harness exists to bound is a disk: a
/// `postgres` image declares one per container, and a force-remove that leaves
/// it behind bounds the containers at one and nothing else. Failure is nothing to
/// act on — a 404 means a sibling removed the corpse first, and the `start` that
/// follows reports whether the name came free.
async fn remove_corpse(docker: &Docker, id: &str) {
    drop(
        docker
            .remove_container(
                id,
                Some(
                    RemoveContainerOptionsBuilder::new()
                        .force(true)
                        .v(true)
                        .build(),
                ),
            )
            .await,
    );
}

/// What a wait for the named container came to.
///
/// More than an `Option`, for the same reason [`Named`] has more than two
/// values: "the wait ended" and "there is nothing there" are different facts,
/// and only a stopped container licenses a force-remove. An `Option` here made
/// them one value, and the caller read a budget that had run out on a sibling
/// still booting as licence to remove that sibling's container.
#[derive(Clone, Debug)]
enum Awaited {
    /// The container published a port and answered on it.
    Answered(u16),
    /// The daemon knows no container of that name. Nothing to remove.
    Absent,
    /// A stopped container holds the name; its id. The only outcome that
    /// licenses a force-remove, and only of this id.
    Corpse(String),
    /// The budget ran out with the container neither answering nor a corpse: a
    /// sibling still booting, or a daemon that could not be asked. It licenses
    /// **nothing**.
    Undecided,
}

/// Wait for the named container to publish a port and answer on it, up to
/// [`BOOT_BUDGET`].
///
/// [`Awaited::Absent`] or [`Awaited::Corpse`] as soon as the daemon says nothing
/// is running under the name — the outcomes the caller may act on — and
/// [`Awaited::Undecided`] when the budget runs out on anything else.
///
/// A [`Named::Unknown`] keeps the wait going rather than ending it, and when the
/// budget does run out it comes back as `Undecided`: a daemon that could not be
/// asked is exactly the answer that must not license a removal, and letting the
/// deadline turn it into one would have been the same conflation one layer along.
async fn await_answer(docker: &Docker, name: &str) -> Awaited {
    let deadline = std::time::Instant::now() + BOOT_BUDGET;
    loop {
        let state = inspect_named(docker, name).await;
        match state {
            Named::Running(Some(port)) if answers(port).await => {
                return Awaited::Answered(port);
            }
            Named::Absent => return Awaited::Absent,
            Named::Corpse(id) => return Awaited::Corpse(id),
            Named::Running(_) | Named::Unknown => {}
        }
        if std::time::Instant::now() >= deadline {
            return Awaited::Undecided;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

/// Start the one container under [`HARNESS_CONTAINER`], retrying; `None` if a
/// sibling started it first.
///
/// Retried rather than tolerated in an assertion: this is the only container a
/// run creates, so a failure here is a failure of the whole suite and must not be
/// reported as a schema defect.
///
/// Bounded by [`BOOT_BUDGET`] rather than by an attempt count. A name conflict
/// is not an error here — it is the expected outcome for every process but one,
/// on every nextest run — so losing it hands control to [`await_answer`], which
/// waits for the winner instead of racing it again.
async fn start_named(docker: &Docker) -> Option<ContainerAsync<Postgres>> {
    let deadline = std::time::Instant::now() + BOOT_BUDGET;
    loop {
        // Bound per iteration rather than carried across them: the sibling check
        // below returns without reading it, which makes a loop-scoped `last` a
        // dead assignment on that path (`-D unused-assignments`).
        let last = match test_containers::postgres_tagged(PG_TAG)
            .with_container_name(HARNESS_CONTAINER)
            .start()
            .await
        {
            Ok(container) => return Some(container),
            Err(e) => e.to_string(),
        };
        // Somebody else got the name. Wait for theirs to come up rather than
        // fight for it; only when it never does do we go round again. No
        // `is it running` pre-check: `await_answer` returns on the first inspect
        // when the name belongs to a corpse, which is the same question asked
        // once instead of twice.
        if matches!(
            await_answer(docker, HARNESS_CONTAINER).await,
            Awaited::Answered(_)
        ) {
            return None;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "postgres never started under the name {HARNESS_CONTAINER}: {last}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

/// The host port a container publishes for 5432, off its inspect response.
///
/// Read from an inspect rather than by owning a `ContainerAsync`, because owning
/// one is exactly what would remove the container on drop — that is why this
/// question exists apart from `get_host_port_ipv4` at all.
///
/// IPv4 and not "whichever binding the daemon listed first", which is what
/// parsing `docker port` came to: [`url`] dials `127.0.0.1`, so the IPv6 binding
/// is the wrong answer whenever the two differ. Through testcontainers' own
/// [`Ports`], so the adopted port and the created one are resolved by one piece
/// of code.
fn host_port(settings: Option<NetworkSettings>) -> Option<u16> {
    Ports::try_from(settings?.ports?)
        .ok()?
        .map_to_host_port_ipv4(5432_u16)
}

/// Does a Postgres on this port accept a connection and answer?
async fn answers(port: u16) -> bool {
    let Ok(conn) = Database::connect(small_pool(&url(port, "postgres", false))).await else {
        return false;
    };
    conn.execute_raw(Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        "SELECT 1".to_owned(),
    ))
    .await
    .is_ok()
}

/// The process id a per-test database name carries, when it is one this harness
/// minted.
///
/// [`next_database`] mints `t_<pid>_<n>` and nothing else does. Both halves are
/// parsed even though only the first is returned: `t_12_notacounter` is not this
/// harness's name, and reading it as pid 12's would be a guess about somebody
/// else's database.
pub fn owning_pid(name: &str) -> Option<u32> {
    let (pid, counter) = name.strip_prefix("t_")?.split_once('_')?;
    counter.parse::<u32>().ok()?;
    pid.parse().ok()
}

/// Is a process with this id running on this host?
///
/// `None` when the question could not be **asked** — no `ps` on the path, or one
/// that fails to execute. Every caller has to treat that as "do not touch", and
/// it is a distinct value from `Some(false)` for exactly that reason.
///
/// `None` is not the only unusable answer, which is why [`prunable`] calibrates
/// rather than merely checking for it. A `ps` can be present, exit cleanly, and
/// still be answering about a different set of processes than the one the pid
/// came from — Git-Bash's on a Windows runner reports MSYS pids, so a Win32 pid
/// is reliably "not running". That arrives as `Some(false)`, indistinguishable
/// from a genuinely finished run except by asking about a process known to be
/// alive.
///
/// `ps` rather than a signal probe because this file may not add a dependency to
/// reach `kill(2)`, and rather than `/proc` because the harness runs on macOS as
/// much as on Linux.
pub fn process_is_running(pid: u32) -> Option<bool> {
    let out = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "pid="])
        .output()
        .ok()?;
    // A `ps` that lists the process prints its id; one that does not prints
    // nothing, whatever its exit status.
    Some(out.stdout.iter().any(u8::is_ascii_digit))
}

/// May this database be dropped — is it a leftover of a run that has finished?
///
/// This process's own databases need no special case and get none: this process
/// is running, so they fail the same liveness test every other live run's do. A
/// special case that can never fire is a guard nobody can prove by removing it.
///
/// **Calibrated here, not only in the caller.** The module doc claims every
/// failure mode of the liveness question lands on *keep*; that was true of
/// [`prune_stale_databases`], which asks first, and false of this function,
/// which anyone may call. The distinction stopped being academic in the donor on
/// 2026-08-19, when its tier first ran on Windows: Git-Bash puts a `ps` on the
/// runner's PATH, so the question is answerable rather than absent — and it
/// answers in an MSYS pid namespace, where a Win32 pid is nobody. Every live
/// run's database read as droppable, and the only thing standing between that
/// and a `DROP DATABASE` was the one caller that happened to calibrate. A
/// guarantee that holds because of where it is called from is a property of the
/// call site, not of the guard.
pub fn prunable(name: &str) -> bool {
    if !liveness_is_answerable() {
        return false;
    }
    owning_pid(name).is_some_and(|pid| process_is_running(pid) == Some(false))
}

/// Can this host answer the liveness question at all — does `ps` see the process
/// asking?
///
/// Memoised because the answer cannot change while this process lives, and
/// [`prunable`] is asked once per database on a shared server: recomputing it
/// would put a second `ps` behind every row of the prune.
fn liveness_is_answerable() -> bool {
    static ANSWERABLE: OnceLock<bool> = OnceLock::new();
    *ANSWERABLE.get_or_init(|| process_is_running(std::process::id()) == Some(true))
}

/// Drop the per-test databases **finished** runs left on the shared server.
///
/// See the module doc for why the owning process and not a live connection is
/// what decides that. Plain `DROP DATABASE` and never `WITH (FORCE)`, now as a
/// second line rather than as the argument.
async fn prune_stale_databases(port: u16) {
    // Calibrate before dropping anything. `prunable` now does this itself, so
    // this is no longer what makes the prune safe - it is what stops a host that
    // cannot answer the question from opening a connection to ask about every
    // database in turn and keeping none of the answers.
    if process_is_running(std::process::id()) != Some(true) {
        return;
    }
    let Ok(conn) = Database::connect(small_pool(&url(port, "postgres", false))).await else {
        return;
    };
    let Ok(rows) = conn
        .query_all_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            r"SELECT datname AS n FROM pg_database WHERE datname LIKE 't\_%'".to_owned(),
        ))
        .await
    else {
        conn.close().await.expect("close failed pruning query pool");
        return;
    };
    for row in rows {
        let Ok(name) = row.try_get::<String>("", "n") else {
            continue;
        };
        if !prunable(&name) {
            continue;
        }
        // Ignored on purpose: a database a sibling run is still connected to
        // refuses to drop, and skipping it is right even here - the run that
        // owns it has ended, but something is reading it.
        drop(
            conn.execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!("DROP DATABASE {name}"),
            ))
            .await,
        );
    }
    conn.close().await.expect("close pruning pool");
}

/// Create this test's database, clearing a same-named leftover first.
///
/// # Why the drop is not redundant
///
/// [`next_database`] mints `t_<pid>_<n>` and the counter starts at `0` in every
/// process, so the first database of every run is deterministically
/// `t_<pid>_0`. Nothing drops databases at process exit, and [`prunable`]
/// deliberately gives this run's own pid no special case — so when the OS
/// recycles a pid (routine under `cargo nextest`, which spends one pid per
/// test, and on macOS where the pid space wraps at 99998), the prune reads a
/// dead predecessor's `t_<pid>_0` as *this* live process's and keeps it. The
/// `CREATE` then fails with `database already exists` and the run dies naming
/// the harness rather than a guard.
///
/// The drop is provably safe and is not a widening of [`prunable`]'s rule: this
/// name is one this process minted and has not yet created in this run, and no
/// *live* process can be sharing this pid. `IF EXISTS` so the ordinary case —
/// no leftover — costs one statement and no error.
async fn create_fresh_database(port: u16, database: &str) {
    create_database_as(port, database, "").await;
}

/// [`create_fresh_database`] with `options` appended to the `CREATE DATABASE`.
async fn create_database_as(port: u16, database: &str, options: &str) {
    let admin = Database::connect(small_pool(&url(port, "postgres", false)))
        .await
        .expect("connect to the maintenance database");
    admin
        .execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!("DROP DATABASE IF EXISTS {database}"),
        ))
        .await
        .unwrap_or_else(|e| panic!("clear a recycled-pid leftover {database}: {e}"));
    admin
        .execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!("CREATE DATABASE {database}{options}"),
        ))
        .await
        .unwrap_or_else(|e| panic!("create database {database}: {e}"));
    admin.close().await.expect("close maintenance pool");
}

/// One test's own database on the shared server, carrying the applied chain.
#[derive(Clone, Debug)]
pub struct Pg {
    port: u16,
    database: String,
}

impl Pg {
    /// Create a fresh database and apply the whole migration chain to it.
    ///
    /// Applied through the toolkit runner under a `public,bss` search path,
    /// which is the arrangement this gear's chain creates its objects under:
    /// every table in `infra/storage/migrations/` names `bss.<table>` on the
    /// Postgres arm.
    pub async fn applied() -> Self {
        let port = server_port();
        let database = next_database();

        create_fresh_database(port, &database).await;

        let this = Self { port, database };
        let db = this.db().await;
        run_migrations_for_testing(&db, Migrator::migrations())
            .await
            .expect("apply the chain");
        drop(db);
        this
    }

    /// [`Pg::applied`] on a database whose locale is `C` (`LC_COLLATE` and
    /// `LC_CTYPE`), the shape `initdb --locale=C` and `CloudNativePG` give a
    /// cluster: there the database's `lower()` folds ASCII only.
    pub async fn applied_in_c_locale() -> Self {
        let port = server_port();
        let database = next_database();
        create_database_as(
            port,
            &database,
            " TEMPLATE template0 LC_COLLATE 'C' LC_CTYPE 'C'",
        )
        .await;
        let this = Self { port, database };
        let db = this.db().await;
        run_migrations_for_testing(&db, Migrator::migrations())
            .await
            .expect("apply the chain");
        drop(db);
        this
    }

    /// A fresh database with **no** chain applied — for the suites that apply or
    /// roll back the chain themselves.
    pub async fn empty() -> Self {
        let port = server_port();
        let database = next_database();
        create_fresh_database(port, &database).await;
        Self { port, database }
    }

    /// The DSN of this test's database, with or without the `public,bss` search
    /// path the chain and every repository read under.
    #[must_use]
    pub fn url(&self, search_path: bool) -> String {
        url(self.port, &self.database, search_path)
    }

    /// A toolkit [`Db`] — **its own connection pool**, under the search path.
    ///
    /// Called once per racer in a concurrency suite on purpose: two transactions
    /// taken from one pool are two server backends, but the pool is the thing
    /// that could serialize them under a small `max_connections`, and a
    /// concurrency suite must not have its concurrency supplied by luck. This is
    /// precisely what `sqlite::memory:` with `max_conns: Some(1)` cannot offer,
    /// and why this harness had to exist before any real probe could be written.
    pub async fn db(&self) -> Db {
        connect_db(
            &self.url(true),
            ConnectOpts {
                // Small, because one server carries every test's pools at once
                // and Postgres's default is a hundred backends.
                max_conns: Some(2),
                min_conns: Some(0),
                ..ConnectOpts::default()
            },
        )
        .await
        .expect("connect postgres")
    }

    /// A plain `SeaORM` connection, for the raw SQL a suite issues deliberately
    /// past every repository — the layer that cannot see a guard stop refusing,
    /// and the one an out-of-band lock observer must use.
    pub async fn raw(&self) -> DatabaseConnection {
        Database::connect(small_pool(&self.url(false)))
            .await
            .expect("connect plainly")
    }
}

/// Block until some backend **in this test's own database** is waiting on a lock
/// it has not been granted.
///
/// This is what turns a two-task race into a race rather than a coin toss: a
/// backend in a lock wait has already executed everything before the statement
/// that blocked, so observing it proves the loser's statement reached the
/// contested resource *before* the winner committed. Without it the loser could
/// read the winner's committed state, be refused by its own precondition, and
/// the test would be green about nothing.
///
/// **Narrowed to `current_database()`**, which the shared-server harness makes
/// necessary: `pg_locks` is server-wide and a sibling test blocking in its own
/// database would otherwise satisfy this wait. The narrowing goes through
/// `pg_stat_activity` rather than `pg_locks.database`, because the wait a
/// duplicate key or a row lock produces is `locktype = 'transactionid'` and that
/// row's `database` is NULL.
///
/// It is deliberately **not** narrowed by relation: filtering to one table's oid
/// would return zero forever and every wait would time out on a race that was
/// working perfectly.
///
/// # Panics
/// After fifteen seconds, because a race that never contends is a refuted claim
/// and not a slow one.
pub async fn wait_until_a_backend_blocks(conn: &DatabaseConnection) {
    for _ in 0..600_u32 {
        if blocked_backends(conn).await > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("no backend ever blocked: the two statements did not contend");
}

/// How many backends of this database are waiting on a lock they do not hold.
pub async fn blocked_backends(conn: &DatabaseConnection) -> i64 {
    conn.query_one_raw(Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        "SELECT count(*)::bigint AS n
           FROM pg_locks l
           JOIN pg_stat_activity a ON a.pid = l.pid
          WHERE NOT l.granted AND a.datname = current_database()"
            .to_owned(),
    ))
    .await
    .expect("query pg_locks")
    .expect("one row")
    .try_get::<i64>("", "n")
    .expect("read the count")
}

/// A database name unique to this process and this call.
///
/// The process id is in it because the server is shared across binaries and
/// across runs, so a bare counter would collide with a sibling's `t_0` on its
/// very first test.
fn next_database() -> String {
    format!(
        "t_{}_{}",
        std::process::id(),
        NEXT_DATABASE.fetch_add(1, Ordering::Relaxed)
    )
}

fn url(port: u16, database: &str, search_path: bool) -> String {
    let suffix = if search_path {
        "?options=-c%20search_path%3Dpublic,bss"
    } else {
        ""
    };
    format!("postgres://postgres:postgres@127.0.0.1:{port}/{database}{suffix}")
}

fn small_pool(url: &str) -> ConnectOptions {
    let mut options = ConnectOptions::new(url.to_owned());
    options.max_connections(2).min_connections(0);
    options
}
