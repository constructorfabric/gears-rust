//! The per-gear scenario matrix (issue #6291): one set of scenarios that every
//! out-of-process unit of a 1.0 gear runs against a Flight Control host.
//!
//! A gear plugs in by implementing [`GearUnit`] (its node, its directory
//! entries, one contract round trip and one probe request sent with a chosen
//! credential) and expanding
//! [`oop_matrix!`](crate::oop_matrix), which declares one test per
//! [`Scenario`]. Everything else (the Flight Control host, pinned loopback
//! ports, the per-run credentials, the directory questions, restarts, bounds
//! and the failure report) is here.
//!
//! The consumer is the test process itself: it calls the gear through the
//! gear's own client (SDK or generated stub) at the endpoint the directory
//! resolved, so each call crosses a process boundary.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use cf_system_sdks::directory::{InstanceInfo, ProtoInstanceState};
use serde_json::Value;
use tokio::time::sleep;

use crate::binary;
use crate::directory;
use crate::failure::{catch_panics, print_report};
use crate::flight_control::{self, Listeners, NODE as FLIGHT_CONTROL};
use crate::poll::RECHECK;
use crate::readiness;
use crate::topology::{NodeSpec, Running, Topology};

/// The node name of the gear under test.
pub const GEAR: &str = "gear";
/// The variable naming the Flight Control executable
/// (`test-flight-control`, built with its `event-broker` profile).
pub const FLIGHT_CONTROL_BINARY: &str = "E2E_FLIGHT_CONTROL_BINARY";
/// Directory lease the host grants: renewals every two seconds, so a lost
/// registration comes back within a few seconds.
pub const LEASE_TTL: &str = "6s";
/// Bound on the consumer recovering, and on a registration appearing or
/// disappearing in the directory.
pub const RECOVERY: Duration = Duration::from_secs(30);
/// Bound on a gracefully stopped gear leaving the directory. Well under
/// [`LEASE_TTL`], so only a deregistration (not a lease expiry) meets it.
pub const DEREGISTER: Duration = Duration::from_secs(3);
/// Bound on a clean exit after SIGTERM. A gear sets its
/// `oop_http.drain_timeout_secs` below it (see [`DRAIN_TIMEOUT_SECS`]).
pub const SHUTDOWN: Duration = crate::poll::REAP;
/// The drain timeout a gear configures, so its shutdown fits [`SHUTDOWN`].
pub const DRAIN_TIMEOUT_SECS: u64 = 2;
/// The toolkit message logged when the directory had forgotten a record and the
/// process registered it again.
pub const REREGISTERED: &str = "re-registered with the directory after a NOT_FOUND heartbeat";

/// `/readyz` may answer from a report cached for 2 s (`REPORT_CACHE_TTL` in
/// `libs/toolkit/src/healthcheck.rs`), taken before the gear registered its
/// health checks. The gear must therefore answer ready for this long without an
/// unready answer in between: the last answer then comes from those checks.
const READY_CACHE: Duration = Duration::from_millis(2500);

/// The scenarios every gear runs; one test each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scenario {
    /// The gear starts against Flight Control, `/readyz` reports ready, and the
    /// directory resolves the gear to its advertised endpoint.
    ReadyAndResolvable,
    /// A consumer in another process, built on the endpoints the directory
    /// resolved, completes a contract round trip whose answer it checks.
    ConsumerCall,
    /// The probe request without a credential, with only the valid
    /// credential of the other plane, with a bearer Flight Control does not
    /// accept (unless the unit has no tenant plane, see
    /// [`GearUnit::has_tenant_plane`]) and with a platform token nobody
    /// accepts (unless waived, see [`GearUnit::probes_wrong_platform`]) is
    /// refused (`401` / `UNAUTHENTICATED`), while the same request with the
    /// valid credential is served.
    RefusesBadCredentials,
    /// The gear is killed and started again: a new instance registers, the
    /// consumer's existing client completes a round trip again within
    /// [`RECOVERY`], and readiness returns.
    RecoversFromGearRestart,
    /// SIGTERM: the gear exits cleanly within [`SHUTDOWN`] and leaves the
    /// directory within [`DEREGISTER`].
    GracefulShutdown,
    /// Flight Control is killed and started again on the same addresses while
    /// the gear runs: the gear (same process) registers again with the empty
    /// directory and keeps serving its consumer.
    SurvivesFlightControlRestart,
}

impl Scenario {
    /// The scenario's test name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::ReadyAndResolvable => "ready_and_resolvable",
            Self::ConsumerCall => "consumer_call",
            Self::RefusesBadCredentials => "refuses_bad_credentials",
            Self::RecoversFromGearRestart => "recovers_from_gear_restart",
            Self::GracefulShutdown => "graceful_shutdown",
            Self::SurvivesFlightControlRestart => "survives_flight_control_restart",
        }
    }
}

/// Which credential a probe request carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Credential {
    /// The credential the gear's contract requires: the tenant bearer for a
    /// tenant-plane gear, the platform token for a platform-plane gear.
    Valid,
    /// No credential at all.
    Missing,
    /// A platform-plane token the topology does not accept
    /// ([`Fixture::wrong_platform_token`]), and nothing else.
    WrongPlatform,
    /// A well-formed bearer the `AuthN` plugin does not know
    /// ([`Fixture::wrong_bearer`]), and nothing else.
    WrongBearer,
    /// Only the valid credential of the other plane: the platform token on a
    /// tenant-plane call, the tenant bearer on a platform-plane call.
    OtherPlane,
}

/// What a probe request observed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The gear served the call.
    Accepted,
    /// The gear refused the credential: HTTP `401` or gRPC `UNAUTHENTICATED`.
    Refused,
    /// Anything else, described (status, error).
    Failed(String),
}

impl Outcome {
    /// Classifies an HTTP status.
    #[must_use]
    pub fn from_http(status: reqwest::StatusCode) -> Self {
        if status.is_success() {
            Self::Accepted
        } else if status == reqwest::StatusCode::UNAUTHORIZED {
            Self::Refused
        } else {
            Self::Failed(format!("HTTP {status}"))
        }
    }

    /// Classifies a gRPC result.
    pub fn from_grpc<T>(result: &Result<T, tonic::Status>) -> Self {
        match result {
            Ok(_) => Self::Accepted,
            Err(status) if status.code() == tonic::Code::Unauthenticated => Self::Refused,
            Err(status) => Self::Failed(format!("gRPC {:?}: {}", status.code(), status.message())),
        }
    }
}

/// How the directory resolves an entry.
#[derive(Debug, Clone)]
pub enum Locator {
    /// A REST gear, resolved by its directory gear name.
    Rest {
        /// The directory gear name.
        gear: String,
    },
    /// A gRPC contract, resolved by its service name.
    Grpc {
        /// The fully qualified gRPC service name.
        service: String,
    },
}

/// The per-run credentials of one topology. Every value is registered as a
/// topology secret, so a process log that carries one fails the test.
#[allow(
    clippy::struct_field_names,
    reason = "each field is a token; the suffix says so at every use"
)]
pub struct Fixture {
    /// The platform-plane shared secret Flight Control and the gear use.
    pub platform_token: String,
    /// The tenant bearer Flight Control authenticates as
    /// [`flight_control::OWNER_SUBJECT`] in [`flight_control::OWNER_TENANT`].
    pub owner_token: String,
    /// A platform-plane token nobody accepts.
    pub wrong_platform_token: String,
    /// A tenant bearer nobody accepts.
    pub wrong_bearer: String,
}

// Hand-written so a token can never reach a `{:?}` print.
impl std::fmt::Debug for Fixture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fixture").finish_non_exhaustive()
    }
}

impl Fixture {
    fn new() -> Self {
        Self {
            platform_token: uuid::Uuid::new_v4().to_string(),
            owner_token: uuid::Uuid::new_v4().to_string(),
            wrong_platform_token: uuid::Uuid::new_v4().to_string(),
            wrong_bearer: uuid::Uuid::new_v4().to_string(),
        }
    }

    /// The `internal_auth` section for the gear's config.
    #[must_use]
    pub fn platform_auth(&self) -> Value {
        flight_control::platform_auth(&self.platform_token)
    }
}

/// One directory entry of a unit: a gear the unit's process registers, and
/// how it resolves.
#[derive(Debug, Clone)]
pub struct Entry {
    /// The directory gear name (what `ListInstances` takes).
    pub gear_name: String,
    /// What to resolve.
    pub locator: Locator,
    /// The endpoint the directory must resolve [`Self::locator`] to.
    pub advertised: String,
}

/// One out-of-process unit of a gear, as the matrix drives it.
///
/// The unit allocates its own loopback addresses (with
/// [`crate::ports::free_loopback_addr`]) when it is built, so a restart brings
/// it back on the same ones. A unit is one process; it may register several
/// gears ([`Self::entries`]).
#[allow(
    async_fn_in_trait,
    reason = "test-only trait, used with concrete types on one runtime; no Send bound is needed"
)]
pub trait GearUnit {
    /// The consumer-side client, built once per test and reused across
    /// restarts.
    type Consumer;

    /// The gear process, without readiness: the matrix names it [`GEAR`],
    /// starts it after Flight Control, sets `TOOLKIT_DIRECTORY_ENDPOINT`, and
    /// waits for [`Self::readyz_base`]. Its config builder reads the host's endpoints
    /// from the context ([`FLIGHT_CONTROL`] publishes `grpc` and `gateway`).
    fn node(&self, fixture: &Fixture) -> Result<NodeSpec>;

    /// Base URL of the gear's `OoP` HTTP listener (`/readyz` lives there).
    fn readyz_base(&self) -> String;

    /// Every gear the process registers. Non-empty; the consumer is built on
    /// the resolved endpoints in this order.
    fn entries(&self) -> Vec<Entry>;

    /// Whether [`Scenario::RefusesBadCredentials`] sends
    /// [`Credential::WrongPlatform`]. Return `false` only when the probe
    /// request is tenant-plane and the listener serves no platform-plane
    /// route: a wrong platform token is then refused for the missing bearer,
    /// which [`Credential::Missing`] already shows. `Missing` and
    /// [`Credential::OtherPlane`] are always sent.
    fn probes_wrong_platform(&self) -> bool {
        true
    }

    /// Whether the probe request is tenant-plane, so
    /// [`Scenario::RefusesBadCredentials`] also sends
    /// [`Credential::WrongBearer`]. Return `false` only for a unit with no
    /// tenant-plane route (cluster).
    fn has_tenant_plane(&self) -> bool {
        true
    }

    /// Builds the consumer's client on the resolved endpoints (one per entry).
    async fn consumer(&self, fixture: &Fixture, endpoints: &[String]) -> Result<Self::Consumer>;

    /// A contract call through the gear's own client with the valid
    /// credential that writes or reads state and checks the answer (for
    /// example: create, then read back and compare). `Ok` only when the gear
    /// served it and the answer is right.
    async fn round_trip(&self, fixture: &Fixture, consumer: &Self::Consumer) -> Result<()>;

    /// One fixed request, sent with exactly `credential` and nothing else, on
    /// the same route or RPC and the same connection for every credential, so
    /// [`Credential::Valid`] is the positive control of the refusals. A
    /// transport failure is an `Err`; an answer is classified as an
    /// [`Outcome`].
    async fn probe(
        &self,
        fixture: &Fixture,
        consumer: &Self::Consumer,
        credential: Credential,
    ) -> Result<Outcome>;
}

/// The child message when a pinned port was taken before the child bound it.
const ADDRESS_IN_USE: &str = "Address already in use";

/// Builds a unit with `build`, starts Flight Control and the gear, runs
/// `scenario`, screens every process log for the run's secrets, and prints
/// every log when the scenario fails or panics.
///
/// A start that fails because a pinned port was taken in the meantime is
/// retried once with a freshly built unit and fresh host ports.
#[allow(unknown_lints, de1301_no_print_macros)] // the scenario timings go to the test runner's captured output
pub async fn run<G: GearUnit>(build: impl Fn() -> Result<G>, scenario: Scenario) -> Result<()> {
    let started = Instant::now();
    let fixture = Fixture::new();
    let mut unit = build()?;
    let mut running = match start(&unit, &fixture).await {
        Err(error) if format!("{error:#}").contains(ADDRESS_IN_USE) => {
            // The failed start's logs (withheld where a credential leaked).
            print_report(&mut std::io::stderr(), &format!("{error:#}"));
            println!(
                "{}: a pinned port was taken before the child bound it; retrying once with fresh ports",
                scenario.name()
            );
            unit = build()?;
            start(&unit, &fixture).await?
        }
        started => started?,
    };
    println!(
        "{}: topology ready in {} ms",
        scenario.name(),
        started.elapsed().as_millis()
    );
    let outcome = catch_panics(async {
        drive(&unit, &fixture, &mut running, scenario).await?;
        // No credential reached any process log, replaced processes included.
        running.screen_logs()
    })
    .await;
    match outcome {
        Ok(Ok(())) => {
            println!(
                "{}: passed in {} ms",
                scenario.name(),
                started.elapsed().as_millis()
            );
            running.shutdown()
        }
        Ok(Err(error)) => {
            print_report(&mut std::io::stderr(), &running.logs());
            let error = error.context(format!("scenario {} failed", scenario.name()));
            // A leak is reported with the failure, not instead of it.
            match running.screen_logs() {
                Ok(()) => Err(error),
                Err(leak) => Err(error.context(format!("and a credential leaked: {leak:#}"))),
            }
        }
        Err(payload) => {
            print_report(&mut std::io::stderr(), &running.logs());
            if let Err(leak) = running.screen_logs() {
                print_report(
                    &mut std::io::stderr(),
                    &format!("and a credential leaked: {leak:#}"),
                );
            }
            std::panic::resume_unwind(payload)
        }
    }
}

async fn start<G: GearUnit>(unit: &G, fixture: &Fixture) -> Result<Running> {
    let host = binary::validated_env_path(FLIGHT_CONTROL_BINARY)?;
    let listeners: Listeners = flight_control::pinned_listeners()?;
    ensure!(
        !unit.entries().is_empty(),
        "a unit lists no directory entry"
    );
    let base = unit.readyz_base();
    let gear = unit
        .node(fixture)?
        .env_from("TOOLKIT_DIRECTORY_ENDPOINT", |ctx| {
            Ok(ctx.endpoint(FLIGHT_CONTROL, "grpc")?.to_owned())
        })
        .ready(move |process, _ctx| {
            let base = base.clone();
            Box::pin(async move {
                readiness::until_ready(process, &base).await?;
                Ok([("http".to_owned(), base)].into())
            })
        });
    Topology::new()?
        .secrets([
            fixture.platform_token.as_str(),
            fixture.owner_token.as_str(),
            fixture.wrong_platform_token.as_str(),
            fixture.wrong_bearer.as_str(),
        ])
        .node(flight_control::node(
            host,
            &fixture.platform_token,
            &fixture.owner_token,
            listeners,
            Some(LEASE_TTL),
        ))
        .node(gear)
        .start()
        .await
}

async fn drive<G: GearUnit>(
    unit: &G,
    fixture: &Fixture,
    running: &mut Running,
    scenario: Scenario,
) -> Result<()> {
    match scenario {
        Scenario::ReadyAndResolvable => ready_and_resolvable(unit, fixture, running).await,
        Scenario::ConsumerCall => consumer_call(unit, fixture, running).await,
        Scenario::RefusesBadCredentials => refuses_bad_credentials(unit, fixture, running).await,
        Scenario::RecoversFromGearRestart => {
            recovers_from_gear_restart(unit, fixture, running).await
        }
        Scenario::GracefulShutdown => graceful_shutdown(unit, fixture, running).await,
        Scenario::SurvivesFlightControlRestart => {
            survives_flight_control_restart(unit, fixture, running).await
        }
    }
}

fn directory_endpoint(running: &Running) -> Result<String> {
    Ok(running.endpoint(FLIGHT_CONTROL, "grpc")?.to_owned())
}

/// What the directory currently resolves `entry` to.
async fn resolve(entry: &Entry, fixture: &Fixture, running: &Running) -> Result<Option<String>> {
    let directory = directory_endpoint(running)?;
    match &entry.locator {
        Locator::Rest { gear } => {
            directory::resolve_rest(&directory, &fixture.platform_token, gear).await
        }
        Locator::Grpc { service } => {
            directory::resolve_grpc(&directory, &fixture.platform_token, service).await
        }
    }
}

/// The unit's distinct directory gear names.
fn gear_names<G: GearUnit>(unit: &G) -> BTreeSet<String> {
    unit.entries()
        .into_iter()
        .map(|entry| entry.gear_name)
        .collect()
}

/// Every instance the directory lists for the unit's gears.
async fn listed<G: GearUnit>(
    unit: &G,
    fixture: &Fixture,
    running: &Running,
) -> Result<Vec<InstanceInfo>> {
    let directory = directory_endpoint(running)?;
    let mut all = Vec::new();
    for gear in gear_names(unit) {
        all.extend(directory::instances(&directory, &fixture.platform_token, &gear).await?);
    }
    Ok(all)
}

/// Polls until the directory resolves every entry to its advertised
/// endpoint; returns the resolved endpoints in entry order.
async fn until_resolvable<G: GearUnit>(
    unit: &G,
    fixture: &Fixture,
    running: &mut Running,
) -> Result<Vec<String>> {
    let limit = Instant::now() + RECOVERY;
    let mut resolved = Vec::new();
    for entry in unit.entries() {
        loop {
            running.process(GEAR)?.require_live()?;
            // A directory that is down or restarting answers with an error: retry.
            let last = match resolve(&entry, fixture, running).await {
                Ok(Some(endpoint)) if endpoint == entry.advertised => {
                    resolved.push(endpoint);
                    break;
                }
                Ok(other) => format!("{other:?}"),
                Err(error) => format!("{error:#}"),
            };
            ensure!(
                Instant::now() < limit,
                "directory did not resolve {:?} to {} within {RECOVERY:?}; last answer: {last}",
                entry.locator,
                entry.advertised
            );
            sleep(RECHECK).await;
        }
    }
    Ok(resolved)
}

/// Builds the consumer on the endpoints the directory resolves, once the gear
/// is ready to serve it.
async fn resolved_consumer<G: GearUnit>(
    unit: &G,
    fixture: &Fixture,
    running: &mut Running,
) -> Result<G::Consumer> {
    until_settled(unit, running).await?;
    let endpoints = until_resolvable(unit, fixture, running).await?;
    unit.consumer(fixture, &endpoints).await
}

/// Polls the consumer's round trip until it succeeds.
async fn until_round_trip<G: GearUnit>(
    unit: &G,
    fixture: &Fixture,
    consumer: &G::Consumer,
) -> Result<Duration> {
    let started = Instant::now();
    loop {
        let last = match unit.round_trip(fixture, consumer).await {
            Ok(()) => return Ok(started.elapsed()),
            Err(error) => format!("{error:#}"),
        };
        ensure!(
            started.elapsed() < RECOVERY,
            "consumer did not recover within {RECOVERY:?}; last round trip: {last}"
        );
        sleep(RECHECK).await;
    }
}

/// Polls until `/readyz` has answered ready for [`READY_CACHE`] without an
/// unready answer in between.
async fn until_settled<G: GearUnit>(unit: &G, running: &mut Running) -> Result<()> {
    let client = readiness::http_client()?;
    let base = unit.readyz_base();
    let limit = Instant::now() + RECOVERY;
    let mut ready_since = None;
    let mut last_unready = "none".to_owned();
    loop {
        running.process(GEAR)?.require_live()?;
        if let Some(answer) = readiness::unready(&client, &base).await {
            ready_since = None;
            last_unready = answer;
        } else if ready_since.get_or_insert_with(Instant::now).elapsed() >= READY_CACHE {
            return Ok(());
        }
        if Instant::now() >= limit {
            bail!(
                "{base}/readyz was not ready for {READY_CACHE:?} without a break within \
                 {RECOVERY:?}; last unready answer: {last_unready}; /health: {}",
                readiness::health(&client, &base).await
            );
        }
        sleep(RECHECK).await;
    }
}

/// A port pinned for a restart can be taken while the node is down; say so.
fn port_hint(error: anyhow::Error) -> anyhow::Error {
    if format!("{error:#}").contains(ADDRESS_IN_USE) {
        error.context("a port pinned for the restart was taken while the node was down")
    } else {
        error
    }
}

fn serving(instance: &InstanceInfo) -> bool {
    matches!(
        ProtoInstanceState::try_from(instance.state),
        Ok(ProtoInstanceState::Ready | ProtoInstanceState::Healthy)
    )
}

async fn ready_and_resolvable<G: GearUnit>(
    unit: &G,
    fixture: &Fixture,
    running: &mut Running,
) -> Result<()> {
    until_settled(unit, running).await?;
    until_resolvable(unit, fixture, running).await?;
    let instances = listed(unit, fixture, running).await?;
    for gear in gear_names(unit) {
        ensure!(
            instances.iter().any(|i| i.gear_name == gear),
            "the directory lists no instance of gear {gear}: {instances:?}"
        );
    }
    running.process(GEAR)?.require_owned()
}

async fn consumer_call<G: GearUnit>(
    unit: &G,
    fixture: &Fixture,
    running: &mut Running,
) -> Result<()> {
    let consumer = resolved_consumer(unit, fixture, running).await?;
    unit.round_trip(fixture, &consumer)
        .await
        .context("a contract round trip through the directory-resolved endpoint failed")?;
    running.process(GEAR)?.require_owned()
}

async fn refuses_bad_credentials<G: GearUnit>(
    unit: &G,
    fixture: &Fixture,
    running: &mut Running,
) -> Result<()> {
    let consumer = resolved_consumer(unit, fixture, running).await?;
    let mut refused = vec![Credential::Missing, Credential::OtherPlane];
    if unit.probes_wrong_platform() {
        refused.push(Credential::WrongPlatform);
    }
    if unit.has_tenant_plane() {
        refused.push(Credential::WrongBearer);
    }
    for credential in refused {
        let outcome = unit.probe(fixture, &consumer, credential).await?;
        ensure!(
            outcome == Outcome::Refused,
            "a probe with credential {credential:?} was not refused: {outcome:?}"
        );
    }
    // The same request with the valid credential is served: the refusals
    // came from the credential check of a working gear.
    let outcome = unit.probe(fixture, &consumer, Credential::Valid).await?;
    ensure!(
        outcome == Outcome::Accepted,
        "the probe with the valid credential was not served: {outcome:?}"
    );
    running.process(GEAR)?.require_owned()
}

#[allow(unknown_lints, de1301_no_print_macros)] // the recovery time goes to the test runner's captured output
async fn recovers_from_gear_restart<G: GearUnit>(
    unit: &G,
    fixture: &Fixture,
    running: &mut Running,
) -> Result<()> {
    let consumer = resolved_consumer(unit, fixture, running).await?;
    until_round_trip(unit, fixture, &consumer).await?;
    let before: BTreeSet<String> = listed(unit, fixture, running)
        .await?
        .into_iter()
        .map(|instance| instance.instance_id)
        .collect();
    ensure!(!before.is_empty(), "the gear is not listed before the kill");
    let pid = running.process(GEAR)?.pid();
    running.stop(GEAR)?;
    if unit.round_trip(fixture, &consumer).await.is_ok() {
        bail!("a round trip was served while the gear was down");
    }
    let restarted = Instant::now();
    running.restart(GEAR).await.map_err(port_hint)?;
    ensure!(
        running.process(GEAR)?.pid() != pid,
        "the gear was not restarted"
    );
    // The killed instance's record outlives it until its lease expires, so a
    // registration counts only under an instance id not seen before the kill.
    let limit = Instant::now() + RECOVERY;
    loop {
        let instances = listed(unit, fixture, running).await?;
        let fresh = gear_names(unit).into_iter().all(|gear| {
            instances.iter().any(|instance| {
                instance.gear_name == gear
                    && !before.contains(&instance.instance_id)
                    && serving(instance)
            })
        });
        if fresh {
            break;
        }
        ensure!(
            Instant::now() < limit,
            "the restarted gear registered no new serving instance within {RECOVERY:?}: {instances:?}"
        );
        sleep(RECHECK).await;
    }
    until_resolvable(unit, fixture, running).await?;
    let recovered = until_round_trip(unit, fixture, &consumer).await?;
    println!(
        "gear restarted and registered in {} ms; consumer recovered {} ms later",
        restarted.elapsed().saturating_sub(recovered).as_millis(),
        recovered.as_millis()
    );
    until_settled(unit, running).await?;
    running.process(GEAR)?.require_owned()
}

async fn graceful_shutdown<G: GearUnit>(
    unit: &G,
    fixture: &Fixture,
    running: &mut Running,
) -> Result<()> {
    until_resolvable(unit, fixture, running).await?;
    tokio::time::timeout(
        SHUTDOWN + Duration::from_secs(1),
        running.process(GEAR)?.finish(),
    )
    .await
    .context("the gear did not exit after SIGTERM")?
    .context("the gear did not shut down cleanly")?;
    // Well under the lease TTL: only a deregistration clears the record in time.
    let limit = Instant::now() + DEREGISTER;
    loop {
        let mut still = Vec::new();
        for entry in unit.entries() {
            if let Some(endpoint) = resolve(&entry, fixture, running).await? {
                still.push(format!("{:?} resolves to {endpoint}", entry.locator));
            }
        }
        let instances = listed(unit, fixture, running).await?;
        if still.is_empty() && instances.is_empty() {
            return Ok(());
        }
        ensure!(
            Instant::now() < limit,
            "the stopped gear did not leave the directory within {DEREGISTER:?}: {still:?}, listed {instances:?}"
        );
        sleep(RECHECK).await;
    }
}

async fn survives_flight_control_restart<G: GearUnit>(
    unit: &G,
    fixture: &Fixture,
    running: &mut Running,
) -> Result<()> {
    let consumer = resolved_consumer(unit, fixture, running).await?;
    until_round_trip(unit, fixture, &consumer).await?;
    let gear = running.process(GEAR)?.pid();
    ensure!(
        running.process(GEAR)?.find_event(REREGISTERED)?.is_none(),
        "the gear logged a re-registration before Flight Control restarted"
    );
    running.restart(FLIGHT_CONTROL).await.map_err(port_hint)?;
    // The restarted directory starts empty (service-discovery keeps no state),
    // so resolving the gear again proves it registered again.
    until_resolvable(unit, fixture, running).await?;
    let limit = Instant::now() + RECOVERY;
    loop {
        let process = running.process(GEAR)?;
        process.require_owned()?;
        ensure!(
            process.pid() == gear,
            "the gear process changed during the Flight Control restart"
        );
        if process.find_event(REREGISTERED)?.is_some() {
            break;
        }
        ensure!(
            Instant::now() < limit,
            "the gear did not log its re-registration ({REREGISTERED:?}) within {RECOVERY:?}"
        );
        sleep(RECHECK).await;
    }
    until_round_trip(unit, fixture, &consumer).await?;
    until_settled(unit, running).await?;
    running.process(GEAR)?.require_owned()
}

/// Declares one `#[tokio::test]` per [`Scenario`] for the [`GearUnit`] that
/// `$unit` builds. `$unit` is evaluated inside a closure returning
/// `anyhow::Result`, so it may use `?`; it runs again if the start is retried.
///
/// ```ignore
/// oop_harness::oop_matrix!(EventBroker::new()?);
/// ```
#[macro_export]
macro_rules! oop_matrix {
    (@test $name:ident, $scenario:ident, $unit:expr) => {
        #[tokio::test]
        async fn $name() -> anyhow::Result<()> {
            $crate::matrix::run(
                || -> anyhow::Result<_> { Ok($unit) },
                $crate::matrix::Scenario::$scenario,
            )
            .await
        }
    };
    ($unit:expr) => {
        $crate::oop_matrix!(@test ready_and_resolvable, ReadyAndResolvable, $unit);
        $crate::oop_matrix!(@test consumer_call, ConsumerCall, $unit);
        $crate::oop_matrix!(@test refuses_bad_credentials, RefusesBadCredentials, $unit);
        $crate::oop_matrix!(@test recovers_from_gear_restart, RecoversFromGearRestart, $unit);
        $crate::oop_matrix!(@test graceful_shutdown, GracefulShutdown, $unit);
        $crate::oop_matrix!(
            @test survives_flight_control_restart,
            SurvivesFlightControlRestart,
            $unit
        );
    };
}
