//! The reports service with flight-control and the policy, after the broker's
//! job: it runs out of process in either role and registers in the Directory as
//! `reports`. Before it registers, it publishes the example's contract to the
//! platform registry, and a second pod publishing it again changes nothing. It
//! binds its own authentication plugin and selects it at a user's first call;
//! while flight-control is down, that call answers 503 and the next one after
//! flight-control returns is served, and a service started while
//! flight-control is down answers `starting` until it returns, then serves
//! its routes. It refuses at start-up a configuration it
//! cannot run with, naming the key, or a worker client secret left unset,
//! naming the variable, and never goes ready with a wrong platform secret. Its
//! two committed configuration files differ only in the role and the worker
//! tenants, and both pass `check`. In the worker role it signs each tenant's
//! client in at start, and logs a client the identity provider refuses by
//! tenant, client id and kind only, at each start-up attempt until the client
//! signs in. With a running broker, a user's request becomes her ready report
//! and her tenant's activity, logged with the worker's replica id:
//! `REPLICA_ID` of at most 64 bytes, else the host name; a longer or empty one
//! stops start-up, naming the variable. A request the worker can never make a
//! report of, by its subject or by its data, is skipped for good, and the next
//! request on its partition completes.
//!
//! The reports service's one-shot `publish-gts` job, after the broker's: it
//! publishes the example's contract and exits 0, a second run changes nothing,
//! and when flight-control refuses a wrong platform secret it publishes nothing
//! and exits 1.
//!
//! The reports database: each role migrates it at start, and the one-shot
//! `migrate` job, run twice before the service, leaves nothing to apply at
//! start; without its database variable `migrate` exits 1 naming it.
//!
//! A test goes to the target of the process it asserts; past about 25 tests, split by subject.

#[expect(
    dead_code,
    reason = "the harness serves every process-tests target; this target starts every \
              process but not in every way the others do, so some items are unused here"
)]
#[expect(
    unused_imports,
    reason = "the harness serves every process-tests target; this target starts every \
              process but not in every way the others do, so some items are unused here"
)]
mod common;

use std::collections::BTreeSet;
use std::time::{Duration, SystemTime};

use event_broker_expense_reports_test_idp::{Persona, TestClaims, TestIdp};
use reqwest::StatusCode;
use serde_json::{Value, json};
use types_registry_sdk::{
    Entity, EntityKind, GtsId, LifecycleStatus, Origin, Ownership, Provenance,
};

use common::{
    Binaries, BrokerCalls, BrokerTopology, Changes, Contract, EventBases, FlightControl, LineEdit,
    PLATFORM_SECRET, Policy, ReportsDatabase, Role, RunningBroker, START_BOUND, Service, Topology,
    WORKER_A_SECRET, WORKER_B_SECRET, WRONG_SECRET, assert_never_logged, error_block, events,
    expected_document, json_body, position, publications_finished, redact, static_overrides,
};

/// The line the runtime logs for a gear once its database phase has run its
/// migrations (`libs/toolkit/src/runtime/host_runtime.rs:559-564`).
const MIGRATIONS_COMPLETED: &str = "DB migrations completed";

/// The line a worker logs for each tenant whose client did not sign in.
const SIGN_IN_REFUSED: &str = "worker service token refused by the identity provider";

/// The line a worker logs after each start-up attempt that failed.
const START_FAILED: &str = "worker start failed; trying again";

/// The line a worker logs once every tenant consumer joined its group.
const WORKER_READY: &str = "worker ready: every tenant consumer joined";

/// How often a test reads the `TestIdp`'s token request counts while it waits.
const REQUEST_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// The OIDC plugin's instance, as flight-control and the service publish it.
const OIDC_INSTANCE_ID: &str = "gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~cf.builtin.oidc_authn_resolver.plugin.v1";

/// Every instance of the authn-resolver plugin type.
const AUTHN_PLUGIN_INSTANCES: &str =
    "gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~*";

/// The authn-resolver publisher's line of a `publish-gts` report when
/// flight-control refuses the platform secret.
const AUTHN_RESOLVER_REFUSED_LINE: &str = "authn-resolver: refused: authn-resolver: GTS publication \
     refused: authn-resolver: publishing type schema \
     gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~ failed: \
     failed_precondition; reconciliation stopped (read_failed) with 0 rejected and 1 pending of 1 \
     identifiers; gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~: \
     pending.refused (unauthenticated) [INTERNAL_AUTH_FAILED]: failed_precondition: Operation \
     precondition not met";

/// The OIDC plugin publisher's line of a `publish-gts` report when
/// flight-control refuses the platform secret.
const OIDC_PLUGIN_REFUSED_LINE: &str = "oidc-authn-plugin: refused: oidc-authn-plugin: GTS \
     publication refused: oidc-authn-plugin: publishing instance \
     gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~cf.builtin.oidc_authn_resolver.plugin.v1 \
     failed: failed_precondition; reconciliation stopped (read_failed) with 0 rejected and 1 \
     pending of 1 identifiers; \
     gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~cf.builtin.oidc_authn_resolver.plugin.v1: \
     pending.refused (unauthenticated) [INTERNAL_AUTH_FAILED]: failed_precondition: Operation \
     precondition not met";

/// The reports publisher's line of the service's `publish-gts` report when
/// flight-control refuses the platform secret: the topic and the three event
/// types, in id order.
const REPORTS_REFUSED_LINE: &str = "reports: refused: reports: GTS publication refused: reports: \
     publishing entities failed: failed_precondition; reconciliation stopped (read_failed) with 0 \
     rejected and 4 pending of 4 identifiers; \
     gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~: pending.refused \
     (unauthenticated) [INTERNAL_AUTH_FAILED]; \
     gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~: pending.refused \
     (unauthenticated) [INTERNAL_AUTH_FAILED]; \
     gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~: pending.refused \
     (unauthenticated) [INTERNAL_AUTH_FAILED]; \
     gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1: pending.refused \
     (unauthenticated) [INTERNAL_AUTH_FAILED]: failed_precondition: Operation precondition not met";

/// The example's topic, as the reports gear publishes it.
const CONTRACT_TOPICS: &str = "gts.cf.core.events.topic.v1~fabrikam.finance.reports.*";

/// The example's event types, as the reports gear publishes them.
const CONTRACT_EVENT_TYPES: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.*";

/// The lines of the committed service files that differ in the header: the
/// first line names the role, the run and migrate examples name the file and
/// the run example the worker's variables, and the worker file says when the
/// worker secrets' `${VAR}`s are expanded.
const HEADER_LINE_STARTS: [&str; 8] = [
    "# The reports service's configuration for the ",
    "#   APP__OOP_HTTP__ADVERTISE_URI=",
    "#   WORKER_A_CLIENT_SECRET=",
    "#   reports-oop --config ",
    "# The worker secrets' `${VAR}`s are expanded only when ",
    "# (examples/event-broker-expense-reports/reports/reports/src/gear.rs, `init`;",
    "# libs/toolkit/src/context.rs:426-436, `config_expanded`). `check` only",
    "# deserializes the file and never starts a gear, ",
];

/// The `role:` line and the `worker_tenants` lines of the committed service
/// files.
const ROLE_LINE_START: &str = "      role: ";
const TENANTS_LINE_START: &str = "      worker_tenants:";
const TENANT_LINE_START: &str = "        - { tenant_id: ";

/// The service processes' topology with the tests' secrets, after the
/// broker's job published the event base types to flight-control.
fn topology<'a>(
    binaries: &'a Binaries,
    idp: &'a TestIdp,
    bases: &'a EventBases<'a>,
    policy: &'a Policy,
) -> Topology<'a> {
    Topology::new(binaries, idp, bases, policy)
}

/// The committed document `file` of the events crate (`reports/reports-sdk/schemas/`).
fn committed_contract(file: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../reports/reports-sdk/schemas")
        .join(file);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse {file}: {error}"))
}

/// The example's contract as flight-control's registry holds it once
/// admitted: each document as committed, with what the registry derives for
/// an event type from the event base type the broker published. `origin`, set
/// by the registry, is `None` here.
struct AdmittedContract;

impl AdmittedContract {
    /// The topic and the three event types, sorted by id.
    fn entities() -> [Entity; 4] {
        let topic = "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1";
        let report = "gts.fabrikam.finance.reports.report.v1~";
        [
            Self::entity(
                topic,
                EntityKind::Instance,
                committed_contract(&format!("{topic}.json")),
            ),
            Self::event_type(
                "completed",
                "gts.fabrikam.finance.reports.activity.v1~",
                "/subject_tenant",
            ),
            Self::event_type("ready", report, "/subject_tenant"),
            Self::event_type("requested", report, "/id"),
        ]
    }

    /// The event type `name` on the example's topic, with its traits and what
    /// the registry derives from the base.
    fn event_type(name: &str, subject_type: &str, partition_key: &str) -> Entity {
        let id = format!("gts.cf.core.events.event.v1~fabrikam.finance.reports.{name}.v1~");
        let content = committed_contract(&format!("{id}.schema.json"));
        Entity {
            resolved_schema: Some(expected_document(&format!("{id}.resolved_schema.json"))),
            effective_traits: Some(json!({
                "topic": "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1",
                "allowed_subject_types": [subject_type],
                "partition_key": partition_key,
            })),
            effective_traits_schema: Some(expected_document(
                "gts.cf.core.events.event.v1~.effective_traits_schema.json",
            )),
            provenance: Some(Provenance {
                compatibility_check_skipped: false,
            }),
            ..Self::entity(&id, EntityKind::TypeSchema, content)
        }
    }

    /// The active global entity `id` holding `content`, with no field a type
    /// schema alone carries.
    fn entity(id: &str, kind: EntityKind, content: Value) -> Entity {
        let Ok(gts_id) = GtsId::try_new(id) else {
            panic!("{id} is an id");
        };
        Entity {
            gts_uuid: gts_id.to_uuid(),
            gts_id,
            kind,
            lifecycle_status: LifecycleStatus::Active,
            ownership: Ownership::Global,
            origin: None,
            content: Some(content),
            resolved_schema: None,
            effective_traits: None,
            effective_traits_schema: None,
            provenance: None,
        }
    }
}

/// The message of the line only the out-of-process bootstrap logs
/// (`toolkit::bootstrap::oop`); `run_server`, the in-process path, never logs
/// it.
const OUT_OF_PROCESS_START: &str = "OoP gear bootstrap starting";

/// The service ran out of process up to its refusal: the bootstrap logged its
/// start once, for the `reports` gear against the Directory at
/// `directory_endpoint`, before the 0-based line `refusal`.
fn assert_out_of_process_before(lines: &[String], refusal: usize, directory_endpoint: &str) {
    let started = events(lines, OUT_OF_PROCESS_START);
    let [fields] = started.as_slice() else {
        panic!("{} out-of-process start line(s), expected 1", started.len());
    };
    assert_eq!(
        *fields,
        json!({
            "message": OUT_OF_PROCESS_START,
            "gear": "reports",
            "instance_id": fields["instance_id"],
            "directory_endpoint": directory_endpoint,
        })
    );
    let started_at = position(lines, OUT_OF_PROCESS_START);
    assert!(
        started_at.is_some_and(|started_at| started_at < refusal),
        "out-of-process start at {started_at:?}, refusal at {refusal}"
    );
}

/// A committed service file read as text, split in two.
struct ServiceFile<'a> {
    /// Every line but the header lines, the `role:` line and the
    /// `worker_tenants` lines, with its 1-based number.
    shared: Vec<(usize, &'a str)>,
    /// The `role:` line and the `worker_tenants` lines.
    role_and_tenants: Vec<&'a str>,
}

impl<'a> ServiceFile<'a> {
    fn split(text: &'a str) -> Self {
        let mut file = Self {
            shared: Vec::new(),
            role_and_tenants: Vec::new(),
        };
        for (index, line) in text.lines().enumerate() {
            if HEADER_LINE_STARTS
                .iter()
                .any(|start| line.starts_with(start))
            {
                continue;
            }
            if [ROLE_LINE_START, TENANTS_LINE_START, TENANT_LINE_START]
                .iter()
                .any(|start| line.starts_with(start))
            {
                file.role_and_tenants.push(line);
            } else {
                file.shared.push((index + 1, line));
            }
        }
        file
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_service_registers_as_reports_in_both_roles() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = topology(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let mut api = Service::start(&topology, Role::Api).await;
    let mut worker = Service::start(&topology, Role::Worker).await;

    let mut instances = Vec::new();
    for service in [&mut api, &mut worker] {
        let registered = service
            .wait_for_event("registered with DirectoryService")
            .await;
        assert_eq!(registered["gear"], "reports", "{registered}");
        let Some(instance) = registered["instance"].as_str() else {
            panic!("the registration names its instance: {registered}");
        };
        instances.push(instance.to_owned());
    }
    instances.sort();
    assert_eq!(
        *api.variables(),
        BTreeSet::from(
            [
                "APP__LOGGING__DEFAULT__CONSOLE_FORMAT",
                "APP__OOP_HTTP__ADVERTISE_URI",
                "APP__OOP_HTTP__ALLOW_LOOPBACK_ADVERTISE",
                "APP__OOP_HTTP__INTERNAL_AUTH__SECRET",
                "APP__OOP_HTTP__LISTEN_ADDR",
                "APP__SERVER__HOME_DIR",
                "REPORTS_DATABASE_URL",
                "TOOLKIT_DIRECTORY_ENDPOINT",
            ]
            .map(str::to_owned)
        )
    );
    assert_eq!(
        *worker.variables(),
        BTreeSet::from(
            [
                "APP__LOGGING__DEFAULT__CONSOLE_FORMAT",
                "APP__OOP_HTTP__ADVERTISE_URI",
                "APP__OOP_HTTP__ALLOW_LOOPBACK_ADVERTISE",
                "APP__OOP_HTTP__INTERNAL_AUTH__SECRET",
                "APP__OOP_HTTP__LISTEN_ADDR",
                "APP__SERVER__HOME_DIR",
                "REPLICA_ID",
                "REPORTS_DATABASE_URL",
                "TOOLKIT_DIRECTORY_ENDPOINT",
                "WORKER_A_CLIENT_SECRET",
                "WORKER_B_CLIENT_SECRET",
            ]
            .map(str::to_owned)
        )
    );
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let gears = flight_control
        .gears_once_all_healthy(&alice, "reports", 2)
        .await;
    let Some(gears) = gears.as_array() else {
        panic!("the gear list is an array: {gears}");
    };
    let names: Vec<&str> = gears
        .iter()
        .filter_map(|gear| gear["name"].as_str())
        .collect();
    assert_eq!(
        names,
        [
            "api-gateway",
            "authn-resolver",
            "authz-resolver",
            "event-broker",
            "grpc-hub",
            "oidc-authn-plugin",
            "reports",
            "service-discovery",
            "types-registry",
        ]
    );
    let [reports] = gears
        .iter()
        .filter(|gear| gear["name"] == "reports")
        .collect::<Vec<_>>()[..]
    else {
        panic!("one reports in {gears:?}");
    };
    let mut reports = reports.clone();
    if let Some(listed) = reports["instances"].as_array_mut() {
        listed.sort_by_key(|instance| instance["instance_id"].to_string());
    }
    let instance = |id: &str| json!({ "instance_id": id, "version": "0.1.0", "state": "healthy", "grpc_services": {} });
    assert_eq!(
        reports,
        json!({
            "name": "reports",
            "version": "0.1.0",
            "capabilities": [],
            "dependencies": [],
            "deployment_mode": "out_of_process",
            "instances": [instance(&instances[0]), instance(&instances[1])],
        })
    );

    let pdp = format!("Some({:?})", policy.url(""));
    let registry = format!("Some({:?})", flight_control.url(""));
    // authn-resolver names the registry twice: as a consumer of its contract,
    // and as the publisher of its plugin schema. reports names it once, as the
    // publisher of the example's contract.
    let expected_overrides = [
        ("authn-resolver", "types-registry", registry.as_str()),
        ("authn-resolver", "types-registry", registry.as_str()),
        ("oidc-authn-plugin", "types-registry", registry.as_str()),
        ("reports", "authz-resolver", pdp.as_str()),
        ("reports", "types-registry", registry.as_str()),
    ]
    .map(|(owner, dep, endpoint)| (owner.to_owned(), dep.to_owned(), endpoint.to_owned()));
    for service in [&api, &worker] {
        let mut overrides = static_overrides(&service.output().redacted_lines());
        overrides.sort();
        assert_eq!(overrides, expected_overrides);
    }

    for lines in [
        api.output(),
        worker.output(),
        policy.output(),
        flight_control.output(),
    ]
    .map(common::Output::lines_for_leak_check)
    {
        for secret in [PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET] {
            assert_never_logged(secret, &lines);
        }
    }
}

/// At start the worker signs each configured tenant's client in at the
/// `TestIdp`, with one token request per client. That the identity check
/// accepts each token is proven in process by the service's `worker_sign_in`
/// tests.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_signs_each_tenants_client_in_once_at_start() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let topology = topology(&binaries, &idp, &bases, &policy);
    let deadline = tokio::time::Instant::now() + START_BOUND;
    let worker = Service::start_unready(&topology, Role::Worker, &Changes::default()).await;

    let requests = loop {
        let requests = ["reports-worker-a", "reports-worker-b"]
            .map(|client_id| idp.client_credentials_requests(client_id));
        if requests.iter().all(|count| *count > 0) {
            break requests;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "token requests of reports-worker-a and reports-worker-b {requests:?} within \
             {START_BOUND:?}; the worker's output:\n{}",
            worker.output().text()
        );
        tokio::time::sleep(REQUEST_POLL_INTERVAL).await;
    };
    assert_eq!(requests, [1, 1]);

    for lines in [
        worker.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ]
    .map(common::Output::lines_for_leak_check)
    {
        for secret in [PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET] {
            assert_never_logged(secret, &lines);
        }
    }
}

/// A worker client the identity provider refuses is logged at each start-up
/// attempt, by tenant, client id and kind only, and each failed attempt is
/// logged with the wait before the next: 1 s, then 2 s. The next tenant's
/// client signs in once and stays signed in across the attempts, and the
/// worker answers `/readyz` 503 meanwhile. Once the identity provider accepts
/// the client again, the next attempt signs it in, the worker logs that it is
/// ready and answers `/readyz` 200. Neither worker secret appears in any line
/// of any process.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_worker_client_is_retried_and_the_worker_is_ready_once_accepted() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = topology(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    idp.refuse_client("reports-worker-a");
    let mut worker = Service::start_unready(&topology, Role::Worker, &Changes::default()).await;

    let failed = worker
        .wait_for_events_by(START_FAILED, 2, tokio::time::Instant::now() + START_BOUND)
        .await;
    let refused = events(&worker.output().redacted_lines(), SIGN_IN_REFUSED);
    let requests_b = idp.client_credentials_requests("reports-worker-b");
    let readyz = worker.readyz().await;
    idp.accept_client("reports-worker-a");
    let ready = worker.wait_for_event(WORKER_READY).await;
    worker.wait_until_ready().await;

    // A third attempt may already have begun when the lines are read: only
    // the first two of each are asserted.
    let refused_line = json!({
        "message": SIGN_IN_REFUSED,
        "tenant": TENANT_A,
        "client_id": "reports-worker-a",
        "kind": "refused (HTTP 401)",
    });
    let failed_line = |attempt: u32, retry_in_ms: u64| {
        json!({
            "message": START_FAILED,
            "replica": HARNESS_REPLICA_ID,
            "attempt": attempt,
            "retry_in_ms": retry_in_ms,
            "error": format!(
                "worker sign-in for tenant {TENANT_A} as client reports-worker-a failed: \
                 refused (HTTP 401)"
            ),
        })
    };
    let (Some(first_refused), Some(first_failed)) = (refused.get(..2), failed.get(..2)) else {
        panic!("two refused lines and two failed attempts: {refused:?}, {failed:?}");
    };
    assert_eq!(
        (first_refused, first_failed),
        (
            &[refused_line.clone(), refused_line][..],
            &[failed_line(1, 1000), failed_line(2, 2000)][..],
        )
    );
    assert_eq!((requests_b, readyz), (1, StatusCode::SERVICE_UNAVAILABLE));
    let refused_total = events(&worker.output().redacted_lines(), SIGN_IN_REFUSED).len();
    assert_eq!(
        (
            ready,
            idp.client_credentials_requests("reports-worker-a"),
            idp.client_credentials_requests("reports-worker-b"),
            worker.readyz().await,
        ),
        (
            json!({
                "message": WORKER_READY,
                "replica": HARNESS_REPLICA_ID,
                "tenants": format!("{TENANT_A}, {TENANT_B}"),
            }),
            refused_total + 1,
            1,
            StatusCode::OK,
        )
    );

    let lines = [
        worker.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
        broker.output(),
    ]
    .map(common::Output::lines_for_leak_check)
    .concat();
    assert_never_logged(WORKER_A_SECRET, &lines);
    assert_never_logged(WORKER_B_SECRET, &lines);
}

/// The bound on each request to the running broker or the api with its body,
/// each SSE frame and each wait for an event on a stream.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

/// The api's submit route.
const SUBMIT_ROUTE: &str = "/reports/v1/reports";

/// The api's route the page reads its sign-in settings from.
const SIGN_IN_ROUTE: &str = "/reports/v1/sign-in";

/// Sent on every submission, so the `trace_id` of an error body is this
/// trace's.
const TRACE_PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

/// The line the listener logs when it cannot reach the authentication backend
/// to validate a bearer.
const AUTHN_UNAVAILABLE: &str = "bearer token validation: authentication backend unavailable";

/// The line authn-resolver logs once it selected its plugin instance.
const PLUGIN_SELECTED: &str = "Selected authn_resolver plugin instance";

/// `POST /reports/v1/reports` of in-bound amounts on `api` as `token`, within
/// [`REQUEST_BOUND`] and with [`TRACE_PARENT`].
async fn submit(api: &Service, token: &str) -> reqwest::Response {
    bounded_client()
        .post(api.url(SUBMIT_ROUTE))
        .bearer_auth(token)
        .header("traceparent", TRACE_PARENT)
        .json(&json!({ "travel_cents": 12000, "meals_cents": 3500 }))
        .send()
        .await
        .unwrap_or_else(|error| panic!("submit to the api: {error}"))
}

/// `GET /reports/v1/sign-in` on `api` with no token, within
/// [`REQUEST_BOUND`].
async fn read_sign_in(api: &Service) -> reqwest::Response {
    bounded_client()
        .get(api.url(SIGN_IN_ROUTE))
        .send()
        .await
        .unwrap_or_else(|error| panic!("read the sign-in settings: {error}"))
}

/// A client whose every request is bounded by [`REQUEST_BOUND`].
fn bounded_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(REQUEST_BOUND)
        .build()
        .unwrap_or_else(|error| panic!("build the HTTP client: {error}"))
}

/// The status of `response` and its `Retry-After` value.
fn status_and_retry_after(response: &reqwest::Response) -> (StatusCode, Option<String>) {
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned());
    (response.status(), retry_after)
}

/// The line a worker logs when its handler takes a request.
const REQUEST_RECEIVED: &str = "report request received";

/// The line a worker logs once a report and its two results committed.
const READY_COMMITTED: &str = "report ready committed";

/// The line a worker logs once a tenant's producer prepared its event types.
const TYPES_PREPARED: &str = "event types prepared";

/// The line a worker logs when it commits past a request whose envelope can
/// never make a report.
const SKIPPED_FOR_GOOD: &str = "report request cannot become a report; skipped";

/// The line a worker logs when it commits past a request whose data does not
/// decode as a report request.
const SKIPPED_UNDECODABLE: &str = "report request cannot be decoded; skipped";

const REQUESTED: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~";
const READY: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~";
const COMPLETED: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~";
const REPORT_SUBJECT_TYPE: &str = "gts.fabrikam.finance.reports.report.v1~";
const ACTIVITY_SUBJECT_TYPE: &str = "gts.fabrikam.finance.reports.activity.v1~";

const TENANT_A: &str = "a0000000-0000-4000-8000-000000000001";
const TENANT_B: &str = "b0000000-0000-4000-8000-000000000002";
const ALICE: &str = "11000000-0000-4000-8000-000000000001";

/// A replica id of exactly 64 bytes, the most `reports.handled_by` holds.
const REPLICA_ID_AT_BOUND: &str =
    "reports-worker-0123456789abcdef0123456789abcdef0123456789abcdefg";
const _: () = assert!(REPLICA_ID_AT_BOUND.len() == 64);

/// The replica id the harness gives a worker whose test sets none.
const HARNESS_REPLICA_ID: &str = "reports-worker-0";

/// The source the worker's producer stamps on every result it publishes.
const WORKER_SOURCE: &str = "reports-worker";

/// Alice requests a report in tenant A. Tenant A's worker, signed in as its
/// own client, takes the request and logs it, with its replica id of exactly
/// 64 bytes; it commits the report with its two results and logs that. Alice,
/// reading only her own events, gets the ready event she owns, which names
/// the report; reading her whole tenant, she gets its activity event, which
/// has no owner and no data. That each read shows a worker result also proves
/// the worker read and wrote as its tenant's signed-in client.
#[tokio::test(flavor = "multi_thread")]
async fn a_users_request_becomes_her_ready_report_and_the_tenants_activity() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = topology(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let mut worker = Service::start_with(
        &topology,
        Role::Worker,
        &Changes {
            env: vec![("REPLICA_ID", REPLICA_ID_AT_BOUND.to_owned())],
            unset: Vec::new(),
            line_edits: Vec::new(),
        },
    )
    .await;
    let calls = BrokerCalls::new(&broker);
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let request_id = "e5300000-0000-4000-8000-000000000001";
    let report_id = "f5300000-0000-4000-8000-000000000001";

    let published = calls
        .publish(
            &alice,
            &json!({
                "id": request_id,
                "type": REQUESTED,
                "subject_tenant": TENANT_A,
                "source": "process-tests",
                "subject": report_id,
                "subject_type": REPORT_SUBJECT_TYPE,
                "subject_owner": ALICE,
                "occurred_at": "2026-12-02T10:00:00Z",
                "data": { "travel_cents": 12000, "meals_cents": 3500 },
            }),
        )
        .await;
    assert_eq!(published, (StatusCode::ACCEPTED, String::new()));

    let received = worker.wait_for_event(REQUEST_RECEIVED).await;
    assert_eq!(
        received,
        json!({
            "message": REQUEST_RECEIVED,
            "tenant": TENANT_A,
            "owner": ALICE,
            "event_type": REQUESTED,
            "sequence": 1,
            "replica": REPLICA_ID_AT_BOUND,
        })
    );
    let committed = worker.wait_for_event(READY_COMMITTED).await;
    assert_eq!(
        committed,
        json!({
            "message": READY_COMMITTED,
            "tenant": TENANT_A,
            "owner": ALICE,
            "event_type": READY,
            "sequence": 1,
            "report_id": report_id,
            "replica": REPLICA_ID_AT_BOUND,
        })
    );

    let mut readies = calls.read_from_earliest(&alice, READY, "only_mine").await;
    let (kind, ready) = readies.next_after_heartbeats(REQUEST_BOUND).await;
    // The worker's builder mints the id and stamps `occurred_at` with its
    // clock, and `sequence_time` is the broker's: each is read back.
    let read_back = |frame: &Value, member: &str| frame["payload"][member].clone();
    assert_eq!(
        (kind.as_str(), &ready),
        (
            "event",
            &json!({
                "kind": "event",
                "payload": {
                    "id": read_back(&ready, "id"),
                    "type": READY,
                    "subject_tenant": TENANT_A,
                    "source": WORKER_SOURCE,
                    "subject": report_id,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": read_back(&ready, "occurred_at"),
                    "trace_parent": null,
                    "data": { "report_id": report_id },
                    // The ready type keeps the default partition key, the
                    // event's tenant: tenant A hashes to partition 5 of 8.
                    // Ready is enqueued first, so it drains first.
                    "partition": 5,
                    "sequence": 1,
                    "sequence_time": read_back(&ready, "sequence_time"),
                },
            }),
        )
    );

    let mut activity = calls
        .read_from_earliest(&alice, COMPLETED, "entire_tenant")
        .await;
    let (kind, completed) = activity.next_after_heartbeats(REQUEST_BOUND).await;
    assert_eq!(
        (kind.as_str(), &completed),
        (
            "event",
            &json!({
                "kind": "event",
                "payload": {
                    "id": read_back(&completed, "id"),
                    "type": COMPLETED,
                    "subject_tenant": TENANT_A,
                    "source": WORKER_SOURCE,
                    "subject": TENANT_A,
                    "subject_type": ACTIVITY_SUBJECT_TYPE,
                    // No `subject_owner`: the event has no owner, and the
                    // broker leaves the member out. `data` is the payload
                    // type with no properties, an empty object.
                    "occurred_at": read_back(&completed, "occurred_at"),
                    "trace_parent": null,
                    "data": {},
                    // The same partition key as ready: the tenant's
                    // partition 5, after the ready event.
                    "partition": 5,
                    "sequence": 2,
                    "sequence_time": read_back(&completed, "sequence_time"),
                },
            }),
        )
    );
    assert_ne!(read_back(&ready, "id"), read_back(&completed, "id"));

    for output in [
        worker.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        for secret in [PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET] {
            assert_never_logged(secret, &output.lines_for_leak_check());
        }
    }
}

/// `REPLICA_ID` names the pod in `reports.handled_by`, which holds at most 64
/// bytes. A worker started with one of 65 bytes, or with an empty one, stops
/// in the reports gear's `init`, after the platform-registry publication and
/// before any registration in the Directory or any broker call, and `main`'s
/// error names the variable and the bound.
#[tokio::test(flavor = "multi_thread")]
async fn a_replica_id_longer_than_64_bytes_fails_start_up_naming_it() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let topology = topology(&binaries, &idp, &bases, &policy);

    for (replica_id, refusal) in [
        (
            format!("{REPLICA_ID_AT_BOUND}h"),
            "    REPLICA_ID is 65 bytes; a replica id is 1 to 64 bytes, the length of \
             reports.handled_by",
        ),
        (
            String::new(),
            "    REPLICA_ID is empty; a replica id is 1 to 64 bytes, the length of \
             reports.handled_by",
        ),
    ] {
        let finished = Service::run_to_exit(
            &topology,
            Role::Worker,
            &Changes {
                env: vec![("REPLICA_ID", replica_id)],
                unset: Vec::new(),
                line_edits: Vec::new(),
            },
        )
        .await;

        let text = finished.output.text();
        assert_eq!(finished.status.code(), Some(1), "{text}");
        // The error `main` returns, as one block of lines found by its first
        // line. The console log writer runs on its own thread, so a log line
        // may land before or after it.
        let lines = finished.output.redacted_lines();
        let error = "Error: initialization failed for gear 'reports'";
        let Some(start) = lines.iter().position(|line| line == error) else {
            panic!("no line {error:?}: {text}");
        };
        assert_eq!(
            error_block(&lines[start..]),
            [error, "", "Caused by:", refusal],
            "{text}"
        );
        assert_out_of_process_before(&lines, start, &flight_control.directory_endpoint());
        // The absence is a cross-check only: the console log writer can lose
        // the `registered with DirectoryService` line at exit, so its absence
        // alone proves nothing. The guards are structural:
        // `Service::run_to_exit` fails the test if a `/readyz` poll answers
        // 200, and the report read above is the start-up refusal, which the
        // config check raises before any gear can register.
        assert_eq!(position(&lines, "registered with DirectoryService"), None);
        for secret in [PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET] {
            assert_never_logged(secret, &finished.output.lines_for_leak_check());
        }
    }
}

/// A worker started without `REPLICA_ID` names itself by its host name, read
/// as the host's `gethostname`: here the test's own, read from
/// `/proc/sys/kernel/hostname`. Its first line that names the replica, once
/// tenant A's producer prepared its event types at the running broker, holds
/// that name.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "reads the host name from /proc/sys/kernel/hostname (Linux only)"
)]
async fn a_worker_without_replica_id_uses_its_host_name() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = topology(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let host_name = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .unwrap_or_else(|error| panic!("read the host name: {error}"));
    let host_name = host_name.trim_end();
    let mut worker = Service::start_with(
        &topology,
        Role::Worker,
        &Changes {
            env: Vec::new(),
            unset: vec!["REPLICA_ID"],
            line_edits: Vec::new(),
        },
    )
    .await;

    let prepared = worker.wait_for_event(TYPES_PREPARED).await;
    assert_eq!(
        prepared,
        json!({
            "message": TYPES_PREPARED,
            "tenant": TENANT_A,
            "types": format!("{READY}, {COMPLETED}"),
            "replica": host_name,
        })
    );
    assert_eq!(
        *worker.variables(),
        BTreeSet::from(
            [
                "APP__LOGGING__DEFAULT__CONSOLE_FORMAT",
                "APP__OOP_HTTP__ADVERTISE_URI",
                "APP__OOP_HTTP__ALLOW_LOOPBACK_ADVERTISE",
                "APP__OOP_HTTP__INTERNAL_AUTH__SECRET",
                "APP__OOP_HTTP__LISTEN_ADDR",
                "APP__SERVER__HOME_DIR",
                "REPORTS_DATABASE_URL",
                "TOOLKIT_DIRECTORY_ENDPOINT",
                "WORKER_A_CLIENT_SECRET",
                "WORKER_B_CLIENT_SECRET",
            ]
            .map(str::to_owned)
        )
    );
    for output in [worker.output(), broker.output()] {
        for secret in [PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET] {
            assert_never_logged(secret, &output.lines_for_leak_check());
        }
    }
}

/// Alice requests a report whose subject is no report id. The broker and the
/// policy admit it, since a subject is free text, but the worker can never
/// make a report of it: it commits past the request, logs that, and logs no
/// `report request received` for it. Her next request, on the same
/// partition, completes, so the partition moved past the first one, and its
/// ready event is the first Alice reads.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_with_a_subject_that_is_no_report_id_is_skipped_for_good() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = topology(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let mut worker = Service::start(&topology, Role::Worker).await;
    let calls = BrokerCalls::new(&broker);
    let alice = idp.token(TestClaims::of(Persona::Alice));
    // The type's partition key is `/id`: both ids hash to partition 1 of 8.
    let skipped_id = "e5400000-0000-4000-8000-000000000004";
    let next_id = "e5400000-0000-4000-8000-000000000005";
    let report_id = "f5400000-0000-4000-8000-000000000005";

    let published = calls
        .publish(
            &alice,
            &json!({
                "id": skipped_id,
                "type": REQUESTED,
                "subject_tenant": TENANT_A,
                "source": "process-tests",
                "subject": "not-a-report-id",
                "subject_type": REPORT_SUBJECT_TYPE,
                "subject_owner": ALICE,
                "occurred_at": "2026-12-02T10:00:00Z",
                "data": { "travel_cents": 12000, "meals_cents": 3500 },
            }),
        )
        .await;
    assert_eq!(published, (StatusCode::ACCEPTED, String::new()));
    let skipped = worker.wait_for_event(SKIPPED_FOR_GOOD).await;
    assert_eq!(
        skipped,
        json!({
            "message": SKIPPED_FOR_GOOD,
            "tenant": TENANT_A,
            "sequence": 1,
            "missing": "subject",
        })
    );

    let published = calls
        .publish(
            &alice,
            &json!({
                "id": next_id,
                "type": REQUESTED,
                "subject_tenant": TENANT_A,
                "source": "process-tests",
                "subject": report_id,
                "subject_type": REPORT_SUBJECT_TYPE,
                "subject_owner": ALICE,
                "occurred_at": "2026-12-02T10:01:00Z",
                "data": { "travel_cents": 12000, "meals_cents": 3500 },
            }),
        )
        .await;
    assert_eq!(published, (StatusCode::ACCEPTED, String::new()));
    let committed = worker.wait_for_event(READY_COMMITTED).await;
    assert_eq!(
        committed,
        json!({
            "message": READY_COMMITTED,
            "tenant": TENANT_A,
            "owner": ALICE,
            "event_type": READY,
            "sequence": 2,
            "report_id": report_id,
            "replica": HARNESS_REPLICA_ID,
        })
    );
    let lines = worker.output().redacted_lines();
    assert_eq!(
        events(&lines, REQUEST_RECEIVED),
        [json!({
            "message": REQUEST_RECEIVED,
            "tenant": TENANT_A,
            "owner": ALICE,
            "event_type": REQUESTED,
            "sequence": 2,
            "replica": HARNESS_REPLICA_ID,
        })]
    );
    assert_eq!(events(&lines, SKIPPED_FOR_GOOD), [skipped]);

    let mut readies = calls.read_from_earliest(&alice, READY, "only_mine").await;
    let (kind, ready) = readies.next_after_heartbeats(REQUEST_BOUND).await;
    let read_back = |frame: &Value, member: &str| frame["payload"][member].clone();
    assert_eq!(
        (kind.as_str(), &ready),
        (
            "event",
            &json!({
                "kind": "event",
                "payload": {
                    "id": read_back(&ready, "id"),
                    "type": READY,
                    "subject_tenant": TENANT_A,
                    "source": WORKER_SOURCE,
                    "subject": report_id,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": read_back(&ready, "occurred_at"),
                    "trace_parent": null,
                    "data": { "report_id": report_id },
                    "partition": 5,
                    "sequence": 1,
                    "sequence_time": read_back(&ready, "sequence_time"),
                },
            }),
        )
    );
    for output in [worker.output(), broker.output()] {
        for secret in [PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET] {
            assert_never_logged(secret, &output.lines_for_leak_check());
        }
    }
}

/// Alice publishes a request whose travel amount is `2000.0`. The broker
/// admits it, since JSON Schema counts a number with a zero fraction as an
/// integer, but the worker cannot decode it into whole cents: it commits past
/// the request and logs that. Her next request, on the same partition,
/// completes, so the partition moved past the first one, and its ready event
/// is the first Alice reads.
#[tokio::test(flavor = "multi_thread")]
async fn an_undecodable_request_is_skipped_and_the_next_one_on_its_partition_completes() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = topology(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let mut worker = Service::start(&topology, Role::Worker).await;
    let calls = BrokerCalls::new(&broker);
    let alice = idp.token(TestClaims::of(Persona::Alice));
    // The type's partition key is `/id`: both ids hash to partition 4 of 8.
    let skipped_id = "e5410000-0000-4000-8000-000000000001";
    let next_id = "e5410000-0000-4000-8000-000000000005";
    let skipped_report_id = "f5410000-0000-4000-8000-000000000001";
    let report_id = "f5410000-0000-4000-8000-000000000005";

    let published = calls
        .publish(
            &alice,
            &json!({
                "id": skipped_id,
                "type": REQUESTED,
                "subject_tenant": TENANT_A,
                "source": "process-tests",
                "subject": skipped_report_id,
                "subject_type": REPORT_SUBJECT_TYPE,
                "subject_owner": ALICE,
                "occurred_at": "2026-12-02T10:00:00Z",
                "data": { "travel_cents": 2000.0, "meals_cents": 1500 },
            }),
        )
        .await;
    assert_eq!(published, (StatusCode::ACCEPTED, String::new()));
    let skipped = worker.wait_for_event(SKIPPED_UNDECODABLE).await;
    assert_eq!(
        skipped,
        json!({
            "message": SKIPPED_UNDECODABLE,
            "tenant": TENANT_A,
            "sequence": 1,
            "event_type": REQUESTED,
        })
    );

    let published = calls
        .publish(
            &alice,
            &json!({
                "id": next_id,
                "type": REQUESTED,
                "subject_tenant": TENANT_A,
                "source": "process-tests",
                "subject": report_id,
                "subject_type": REPORT_SUBJECT_TYPE,
                "subject_owner": ALICE,
                "occurred_at": "2026-12-02T10:01:00Z",
                "data": { "travel_cents": 2000, "meals_cents": 1500 },
            }),
        )
        .await;
    assert_eq!(published, (StatusCode::ACCEPTED, String::new()));
    let committed = worker.wait_for_event(READY_COMMITTED).await;
    assert_eq!(
        committed,
        json!({
            "message": READY_COMMITTED,
            "tenant": TENANT_A,
            "owner": ALICE,
            "event_type": READY,
            "sequence": 2,
            "report_id": report_id,
            "replica": HARNESS_REPLICA_ID,
        })
    );
    let lines = worker.output().redacted_lines();
    assert_eq!(
        events(&lines, REQUEST_RECEIVED),
        [json!({
            "message": REQUEST_RECEIVED,
            "tenant": TENANT_A,
            "owner": ALICE,
            "event_type": REQUESTED,
            "sequence": 2,
            "replica": HARNESS_REPLICA_ID,
        })]
    );
    assert_eq!(events(&lines, SKIPPED_UNDECODABLE), [skipped]);

    let mut readies = calls.read_from_earliest(&alice, READY, "only_mine").await;
    let (kind, ready) = readies.next_after_heartbeats(REQUEST_BOUND).await;
    let read_back = |frame: &Value, member: &str| frame["payload"][member].clone();
    assert_eq!(
        (kind.as_str(), &ready),
        (
            "event",
            &json!({
                "kind": "event",
                "payload": {
                    "id": read_back(&ready, "id"),
                    "type": READY,
                    "subject_tenant": TENANT_A,
                    "source": WORKER_SOURCE,
                    "subject": report_id,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": read_back(&ready, "occurred_at"),
                    "trace_parent": null,
                    "data": { "report_id": report_id },
                    "partition": 5,
                    "sequence": 1,
                    "sequence_time": read_back(&ready, "sequence_time"),
                },
            }),
        )
    );
    for output in [worker.output(), broker.output()] {
        for secret in [PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET] {
            assert_never_logged(secret, &output.lines_for_leak_check());
        }
    }
}

/// The api authenticates Alice through the OIDC plugin it finds in the
/// platform registry: the plugin binds before the api registers in the
/// Directory, the registry holds that plugin's one instance as flight-control
/// first published it, and her first submission is published (202), after
/// which the api logs the instance it selected.
#[tokio::test(flavor = "multi_thread")]
async fn the_services_authn_plugin_is_bound_and_its_instance_is_in_the_platform_registry() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let started = SystemTime::now();
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = topology(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let mut api = Service::start(&topology, Role::Api).await;
    api.wait_for_event("registered with DirectoryService").await;

    let lines = api.output().redacted_lines();
    let bound = position(&lines, "oidc AuthN plugin admitted and bound");
    let registered = position(&lines, "registered with DirectoryService");
    let (Some(bound), Some(registered)) = (bound, registered) else {
        panic!("bound at {bound:?}, registered at {registered:?}");
    };
    assert!(
        bound < registered,
        "bound at {bound}, registered at {registered}"
    );

    let items = flight_control
        .list_entities(AUTHN_PLUGIN_INSTANCES, EntityKind::Instance)
        .await;
    let read_at = SystemTime::now();
    let [entity] = items.as_slice() else {
        panic!("one plugin instance: {items:?}");
    };
    let Entity {
        gts_id,
        gts_uuid,
        kind,
        lifecycle_status,
        ownership,
        origin,
        content,
        resolved_schema,
        effective_traits,
        effective_traits_schema,
        provenance,
    } = entity.clone();
    let Ok(expected_id) = GtsId::try_new(OIDC_INSTANCE_ID) else {
        panic!("{OIDC_INSTANCE_ID} is an id");
    };
    assert_eq!(gts_uuid, expected_id.to_uuid());
    assert_eq!(gts_id, expected_id);
    assert_eq!(kind, EntityKind::Instance);
    assert_eq!(lifecycle_status, LifecycleStatus::Active);
    assert_eq!(ownership, Ownership::Global);
    // Flight-control publishes the same document first; the service's equal
    // publication changes nothing.
    let Some(Origin::Managed {
        resource_version,
        created_at,
        updated_at,
    }) = origin
    else {
        panic!("a managed origin: {origin:?}");
    };
    assert_eq!(resource_version, 1);
    assert_eq!(created_at, updated_at);
    assert!(
        created_at >= started && created_at <= read_at,
        "{created_at} within the test"
    );
    assert_eq!(
        content,
        Some(json!({
            "id": OIDC_INSTANCE_ID,
            "vendor": "expense-reports",
            "priority": 100,
            "properties": {},
        }))
    );
    assert_eq!(resolved_schema, None);
    assert_eq!(effective_traits, None);
    assert_eq!(effective_traits_schema, None);
    assert_eq!(provenance, None);

    let alice = idp.token(TestClaims::of(Persona::Alice));
    let submitted = submit(&api, &alice).await;
    assert_eq!(submitted.status(), StatusCode::ACCEPTED);
    let body = json_body(submitted).await;
    // The report id is the api's: read back.
    let report_id = body.as_ref().map(|body| body["report_id"].clone());
    assert_eq!(body, Some(json!({ "report_id": report_id })));
    assert_eq!(
        api.wait_for_event(PLUGIN_SELECTED).await,
        json!({ "message": PLUGIN_SELECTED, "plugin_gts_id": OIDC_INSTANCE_ID })
    );

    for output in [
        api.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// With flight-control stopped after the api went ready and before any user
/// call, the api has never selected its authentication plugin, and Alice's
/// first submission finds no registry to list it from: the api answers 503
/// with `Retry-After: 5` and the authentication backend's Problem body, not a
/// 401, and logs that the backend is unavailable. The failed listing is not
/// cached, so once flight-control is restarted in place, her next submission
/// lists the registry again, selects the OIDC plugin once and is published:
/// 202.
#[tokio::test(flavor = "multi_thread")]
async fn a_service_answers_503_while_flight_control_is_down_and_recovers_once_it_returns() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = topology(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let mut api = Service::start(&topology, Role::Api).await;
    let alice = idp.token(TestClaims::of(Persona::Alice));

    flight_control.stop().await;

    let down = submit(&api, &alice).await;
    assert_eq!(
        status_and_retry_after(&down),
        (StatusCode::SERVICE_UNAVAILABLE, Some("5".to_owned()))
    );
    assert_eq!(
        json_body(down).await,
        Some(json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.service_unavailable.v1~",
            "title": "Service Unavailable",
            "status": 503,
            "detail": "Service temporarily unavailable",
            "instance": SUBMIT_ROUTE,
            "trace_id": TRACE_ID,
            "context": { "retry_after_seconds": 5 },
        }))
    );
    assert_eq!(
        api.wait_for_event(AUTHN_UNAVAILABLE).await,
        json!({ "message": AUTHN_UNAVAILABLE })
    );

    flight_control.restart().await;

    let up = submit(&api, &alice).await;
    assert_eq!(up.status(), StatusCode::ACCEPTED);
    let body = json_body(up).await;
    // The report id is the api's: read back.
    let report_id = body.as_ref().map(|body| body["report_id"].clone());
    assert_eq!(body, Some(json!({ "report_id": report_id })));
    api.wait_for_event(PLUGIN_SELECTED).await;
    let lines = api.output().redacted_lines();
    assert_eq!(
        events(&lines, PLUGIN_SELECTED),
        [json!({ "message": PLUGIN_SELECTED, "plugin_gts_id": OIDC_INSTANCE_ID })]
    );
    let (Some(warned), Some(selected)) = (
        position(&lines, AUTHN_UNAVAILABLE),
        position(&lines, PLUGIN_SELECTED),
    ) else {
        panic!("both lines are logged");
    };
    assert!(
        warned < selected,
        "unavailable at {warned}, selected at {selected}"
    );
    for output in [
        api.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// Flight-control is stopped after both jobs ran and the policy and the
/// broker started, and the api is started then. It binds its listener and
/// holds at its GTS publication, which retries a refused connection within
/// its 120 s budget: once it logged a retry, Alice's submission and the
/// sign-in settings each answer 503 `starting` with `Retry-After: 1`, as every
/// path but the probes does before the service's routes attach, `/healthz`
/// answers 200 `ok` and a `/readyz` poll answers 503. Once flight-control is
/// restarted in place, the api publishes and becomes ready within the start
/// bound of the restart's return, her submission is published (202) and the
/// sign-in settings are served (200).
#[tokio::test(flavor = "multi_thread")]
async fn a_service_started_while_flight_control_is_down_serves_once_it_returns() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = topology(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let alice = idp.token(TestClaims::of(Persona::Alice));

    flight_control.stop().await;
    let mut api = Service::start_unready(&topology, Role::Api, &Changes::default()).await;

    api.wait_for_event("startup publication not admitted yet; retrying")
        .await;
    for starting in [submit(&api, &alice).await, read_sign_in(&api).await] {
        let url = starting.url().path().to_owned();
        let status = status_and_retry_after(&starting);
        let body = starting
            .text()
            .await
            .unwrap_or_else(|error| panic!("read the answer of {url}: {error}"));
        assert_eq!(
            (url.as_str(), status, redact(&body)),
            (
                url.as_str(),
                (StatusCode::SERVICE_UNAVAILABLE, Some("1".to_owned())),
                "starting".to_owned()
            )
        );
    }
    let healthz = bounded_client()
        .get(api.url("/healthz"))
        .send()
        .await
        .unwrap_or_else(|error| panic!("GET /healthz: {error}"));
    let status = healthz.status();
    let body = healthz
        .text()
        .await
        .unwrap_or_else(|error| panic!("read the answer of /healthz: {error}"));
    assert_eq!((status, body.as_str()), (StatusCode::OK, "ok"));
    assert_eq!(api.readyz().await, StatusCode::SERVICE_UNAVAILABLE);

    flight_control.restart().await;
    api.wait_until_ready().await;

    let submitted = submit(&api, &alice).await;
    assert_eq!(submitted.status(), StatusCode::ACCEPTED);
    let body = json_body(submitted).await;
    // The report id is the api's: read back.
    let report_id = body.as_ref().map(|body| body["report_id"].clone());
    assert_eq!(body, Some(json!({ "report_id": report_id })));
    let sign_in = read_sign_in(&api).await;
    assert_eq!(sign_in.status(), StatusCode::OK);
    assert_eq!(
        json_body(sign_in).await,
        Some(json!({
            "url": "https://localhost:8443",
            "realm": "expense-reports",
            "client_id": "reports-web",
        }))
    );
    for output in [
        api.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// The reports gear publishes the example's contract, the topic and the three
/// event types, to the platform registry and waits for its admission before it
/// initializes, so before it registers in the Directory. Each document is
/// admitted as committed, at its first revision.
#[tokio::test(flavor = "multi_thread")]
async fn the_service_publishes_the_contract_before_it_starts() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let started = SystemTime::now();
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let topology = topology(&binaries, &idp, &bases, &policy);
    let mut api = Service::start(&topology, Role::Api).await;
    api.wait_for_event("registered with DirectoryService").await;

    let topics = flight_control
        .list_entities(CONTRACT_TOPICS, EntityKind::Instance)
        .await;
    let types = flight_control
        .list_entities(CONTRACT_EVENT_TYPES, EntityKind::TypeSchema)
        .await;
    let read_at = SystemTime::now();
    let expected = AdmittedContract::entities();
    let ([_], [_, _, _]) = (topics.as_slice(), types.as_slice()) else {
        panic!("one topic and three event types: {topics:?}, {types:?}");
    };
    for (found, expected) in topics.iter().chain(&types).zip(expected) {
        let id = expected.gts_id.id().to_owned();
        // The first revision, admitted during the test.
        let Some(Origin::Managed {
            resource_version,
            created_at,
            updated_at,
        }) = found.origin
        else {
            panic!("{id}: a managed origin: {:?}", found.origin);
        };
        assert_eq!((resource_version, created_at), (1, updated_at), "{id}");
        assert!(
            created_at >= started && created_at <= read_at,
            "{id}: {created_at} within the test"
        );
        let expected = Entity {
            origin: found.origin,
            ..expected
        };
        assert_eq!(*found, expected, "{id}");
    }

    let api_lines = api.output().redacted_lines();
    let admitted = publications_finished(&api_lines, "reports");
    let registered = position(&api_lines, "registered with DirectoryService");
    let ([(admitted_at, fields)], Some(registered)) = (admitted.as_slice(), registered) else {
        panic!("admissions {admitted:?}, registered at {registered:?}");
    };
    assert_eq!(
        *fields,
        json!({
            "message": "reconciliation finished",
            "log_kind": "reconcile_finished",
            "stop": "completed",
            "elapsed_ms": fields["elapsed_ms"],
            "desired": 4,
            "admitted": 4,
            "rejected": 0,
            "pending": 0,
            "undecided": 0,
            "passes": 1,
        })
    );
    assert!(
        *admitted_at < registered,
        "admitted at {admitted_at}, registered at {registered}"
    );

    for output in [
        api.output(),
        bases.output(),
        policy.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// A second pod, the worker after the api, publishes the same contract again:
/// the registry finds it up to date, and every document stays as the first
/// pod's publication left it, revision and timestamps included.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_pod_republishes_the_contract_unchanged() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let topology = topology(&binaries, &idp, &bases, &policy);
    let api = Service::start(&topology, Role::Api).await;
    let topics = flight_control
        .list_entities(CONTRACT_TOPICS, EntityKind::Instance)
        .await;
    let types = flight_control
        .list_entities(CONTRACT_EVENT_TYPES, EntityKind::TypeSchema)
        .await;
    assert_eq!(
        topics
            .iter()
            .chain(&types)
            .map(|entity| entity.gts_id.id())
            .collect::<Vec<_>>(),
        [
            "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1",
            "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~",
            "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~",
            "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~",
        ]
    );

    let mut worker = Service::start_unready(&topology, Role::Worker, &Changes::default()).await;
    worker
        .wait_for_event("registered with DirectoryService")
        .await;

    let worker_lines = worker.output().redacted_lines();
    let republished = publications_finished(&worker_lines, "reports");
    let [(_, fields)] = republished.as_slice() else {
        panic!("one publication of the contract: {republished:?}");
    };
    assert_eq!(
        *fields,
        json!({
            "message": "reconciliation finished",
            "log_kind": "reconcile_finished",
            "stop": "up_to_date",
            "elapsed_ms": fields["elapsed_ms"],
            "desired": 4,
            "admitted": 4,
            "rejected": 0,
            "pending": 0,
            "undecided": 0,
            "passes": 1,
        })
    );
    assert_eq!(
        flight_control
            .list_entities(CONTRACT_TOPICS, EntityKind::Instance)
            .await,
        topics
    );
    assert_eq!(
        flight_control
            .list_entities(CONTRACT_EVENT_TYPES, EntityKind::TypeSchema)
            .await,
        types
    );

    for lines in [&api, &worker]
        .map(Service::output)
        .into_iter()
        .chain([policy.output(), flight_control.output()])
        .map(common::Output::lines_for_leak_check)
    {
        for secret in [PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET] {
            assert_never_logged(secret, &lines);
        }
    }
}

/// The service's `publish-gts` job, after the broker's, publishes the
/// example's contract and exits 0: the registry holds exactly the topic and
/// the three event types, each as committed, at its first revision. No service
/// pod runs here, so the job alone published them. It gets only its home
/// directory and the platform secret.
#[tokio::test(flavor = "multi_thread")]
async fn the_service_publish_gts_publishes_the_contract() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let started = SystemTime::now();
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;

    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;

    let topics = flight_control
        .list_entities(CONTRACT_TOPICS, EntityKind::Instance)
        .await;
    let types = flight_control
        .list_entities(CONTRACT_EVENT_TYPES, EntityKind::TypeSchema)
        .await;
    let read_at = SystemTime::now();
    let expected = AdmittedContract::entities();
    let ([_], [_, _, _]) = (topics.as_slice(), types.as_slice()) else {
        panic!("one topic and three event types: {topics:?}, {types:?}");
    };
    for (found, expected) in topics.iter().chain(&types).zip(expected) {
        let id = expected.gts_id.id().to_owned();
        // The first revision, admitted during the test.
        let Some(Origin::Managed {
            resource_version,
            created_at,
            updated_at,
        }) = found.origin
        else {
            panic!("{id}: a managed origin: {:?}", found.origin);
        };
        assert_eq!((resource_version, created_at), (1, updated_at), "{id}");
        assert!(
            created_at >= started && created_at <= read_at,
            "{id}: {created_at} within the test"
        );
        let expected = Entity {
            origin: found.origin,
            ..expected
        };
        assert_eq!(*found, expected, "{id}");
    }
    assert_eq!(
        *contract.variables(),
        BTreeSet::from(
            [
                "APP__OOP_HTTP__INTERNAL_AUTH__SECRET",
                "APP__SERVER__HOME_DIR",
            ]
            .map(str::to_owned)
        )
    );

    for output in [contract.output(), bases.output(), flight_control.output()] {
        for secret in [
            PLATFORM_SECRET,
            WRONG_SECRET,
            WORKER_A_SECRET,
            WORKER_B_SECRET,
        ] {
            assert_never_logged(secret, &output.lines_for_leak_check());
        }
    }
}

/// A second run of the service's `publish-gts`, as a redeployment runs it,
/// publishes nothing new: it exits 0, and every contract document stays as the
/// first run left it, revision and timestamps included. The proof is the
/// registry alone: each publisher's `up_to_date` line goes through the
/// console's non-blocking writer, which can still hold it when the job exits.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_service_publish_gts_publishes_nothing_new() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let first = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let topics = flight_control
        .list_entities(CONTRACT_TOPICS, EntityKind::Instance)
        .await;
    let types = flight_control
        .list_entities(CONTRACT_EVENT_TYPES, EntityKind::TypeSchema)
        .await;
    assert_eq!(
        topics
            .iter()
            .chain(&types)
            .map(|entity| entity.gts_id.id())
            .collect::<Vec<_>>(),
        [
            "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1",
            "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~",
            "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~",
            "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~",
        ]
    );

    let second = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;

    assert_eq!(
        flight_control
            .list_entities(CONTRACT_TOPICS, EntityKind::Instance)
            .await,
        topics
    );
    assert_eq!(
        flight_control
            .list_entities(CONTRACT_EVENT_TYPES, EntityKind::TypeSchema)
            .await,
        types
    );

    for output in [
        first.output(),
        second.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// Flight-control's gateway refuses every publisher's first call with a wrong
/// platform secret, a refusal the job does not retry: the service's job exits
/// 1 with the report `main` returns, naming each publisher and why, and the
/// registry holds none of the contract.
#[tokio::test(flavor = "multi_thread")]
async fn a_service_publish_with_a_wrong_platform_secret_fails() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;

    let finished = Service::publish_gts(&binaries, &idp, &bases, WRONG_SECRET).await;

    let text = finished.output.text();
    assert_eq!(finished.status.code(), Some(1), "{text}");
    // The error `main` returns, as one block of lines found by its first
    // line. The console log writer runs on its own thread, so a log line may
    // land before or after it.
    let lines = finished.output.redacted_lines();
    let error = "Error: GTS publication failed:";
    let Some(start) = lines.iter().position(|line| line == error) else {
        panic!("no line {error:?}: {text}");
    };
    assert_eq!(
        error_block(&lines[start..]),
        [
            error,
            AUTHN_RESOLVER_REFUSED_LINE,
            OIDC_PLUGIN_REFUSED_LINE,
            REPORTS_REFUSED_LINE
        ],
        "{text}"
    );
    assert_eq!(
        flight_control
            .list_entities(CONTRACT_TOPICS, EntityKind::Instance)
            .await,
        []
    );
    assert_eq!(
        flight_control
            .list_entities(CONTRACT_EVENT_TYPES, EntityKind::TypeSchema)
            .await,
        []
    );

    for lines in
        [&finished.output, flight_control.output()].map(common::Output::lines_for_leak_check)
    {
        for secret in [PLATFORM_SECRET, WRONG_SECRET] {
            assert_never_logged(secret, &lines);
        }
    }
}

/// Each role migrates the reports database at start, before it goes ready. On
/// a fresh file, which the harness gives each process in its own home
/// directory, it applies the gear's six migrations, skips none and logs that
/// once: the gear's three, the outbox's two and the broker SDK's producer
/// registrations.
#[tokio::test(flavor = "multi_thread")]
async fn a_service_on_a_fresh_database_applies_every_migration_at_start_in_both_roles() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let topology = topology(&binaries, &idp, &bases, &policy);
    let mut api = Service::start(&topology, Role::Api).await;
    let mut worker = Service::start_unready(&topology, Role::Worker, &Changes::default()).await;

    for service in [&mut api, &mut worker] {
        service.wait_for_event(MIGRATIONS_COMPLETED).await;
        assert_eq!(
            events(&service.output().redacted_lines(), MIGRATIONS_COMPLETED),
            [json!({
                "message": MIGRATIONS_COMPLETED,
                "gear": "reports",
                "applied": 6,
                "skipped": 0,
            })]
        );
    }

    for lines in [api.output(), worker.output()].map(common::Output::lines_for_leak_check) {
        for secret in [PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET] {
            assert_never_logged(secret, &lines);
        }
    }
}

/// `migrate`, a deployment step, can run more than once: two runs on one
/// database both exit 0 with no error, and the api role started on that
/// database afterwards finds every migration applied. The proof is that
/// start's line, logged while the process runs: `migrate` exits right after
/// its own lines, which the console's non-blocking writer can still hold.
#[tokio::test(flavor = "multi_thread")]
async fn migrating_twice_before_run_leaves_nothing_to_apply_at_start() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let topology = topology(&binaries, &idp, &bases, &policy);
    // Declared before every process that uses it, so it is dropped after them.
    let database = ReportsDatabase::create();
    let shared = Changes {
        env: vec![("REPORTS_DATABASE_URL", database.config_dsn())],
        unset: Vec::new(),
        line_edits: Vec::new(),
    };

    for _ in 0..2 {
        let finished = Service::migrate(&binaries, Role::Api, PLATFORM_SECRET, &shared).await;

        let text = finished.output.text();
        assert_eq!(finished.status.code(), Some(0), "{text}");
        let lines = finished.output.redacted_lines();
        let errors: Vec<&str> = lines
            .iter()
            .map(String::as_str)
            .filter(|line| line.starts_with("Error:"))
            .collect();
        assert_eq!(errors, Vec::<&str>::new(), "{text}");
        assert_eq!(
            finished.variables,
            BTreeSet::from(
                [
                    "APP__LOGGING__DEFAULT__CONSOLE_FORMAT",
                    "APP__OOP_HTTP__INTERNAL_AUTH__SECRET",
                    "APP__SERVER__HOME_DIR",
                    "REPORTS_DATABASE_URL",
                ]
                .map(str::to_owned)
            )
        );
        assert_never_logged(PLATFORM_SECRET, &finished.output.lines_for_leak_check());
    }
    let mut api = Service::start_with(&topology, Role::Api, &shared).await;

    api.wait_for_event(MIGRATIONS_COMPLETED).await;
    assert_eq!(
        events(&api.output().redacted_lines(), MIGRATIONS_COMPLETED),
        [json!({
            "message": MIGRATIONS_COMPLETED,
            "gear": "reports",
            "applied": 0,
            "skipped": 6,
        })]
    );
    assert_never_logged(PLATFORM_SECRET, &api.output().lines_for_leak_check());
}

/// `migrate` with `REPORTS_DATABASE_URL` unset stops before it connects: it
/// exits 1 with the error `main` returns, which names the variable. It needs
/// no other process.
#[tokio::test(flavor = "multi_thread")]
async fn migrate_without_the_database_variable_fails_naming_it() {
    let binaries = Binaries::from_env();

    let finished = Service::migrate(
        &binaries,
        Role::Api,
        PLATFORM_SECRET,
        &Changes {
            env: Vec::new(),
            unset: vec!["REPORTS_DATABASE_URL"],
            line_edits: Vec::new(),
        },
    )
    .await;

    let text = finished.output.text();
    assert_eq!(finished.status.code(), Some(1), "{text}");
    // The error `main` returns, as one block of lines found by its first
    // line. The console log writer runs on its own thread, so a log line may
    // land before or after it.
    let lines = finished.output.redacted_lines();
    let error = "Error: DB migration failed for gear 'reports'";
    let Some(start) = lines.iter().position(|line| line == error) else {
        panic!("no line {error:?}: {text}");
    };
    assert_eq!(
        error_block(&lines[start..]),
        [
            error,
            "",
            "Caused by:",
            "    0: Environment variable \"REPORTS_DATABASE_URL\": environment variable not found",
            "    1: environment variable not found",
        ],
        "{text}"
    );
    assert_eq!(
        finished.variables,
        BTreeSet::from(
            [
                "APP__LOGGING__DEFAULT__CONSOLE_FORMAT",
                "APP__OOP_HTTP__INTERNAL_AUTH__SECRET",
                "APP__SERVER__HOME_DIR",
            ]
            .map(str::to_owned)
        )
    );
    assert_never_logged(PLATFORM_SECRET, &finished.output.lines_for_leak_check());
}

/// Each file is read as text: apart from the header lines that name the role,
/// its run and migrate examples and when the worker secrets' `${VAR}`s are
/// expanded, the files hold the same lines in the same order, and differ only
/// in `role` and `worker_tenants`.
#[test]
fn the_api_and_worker_configurations_differ_only_in_role_and_tenants() {
    let read = |role: Role| {
        let path = role.committed_path();
        std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
    };
    let (api, worker) = (read(Role::Api), read(Role::Worker));
    let (api, worker) = (ServiceFile::split(&api), ServiceFile::split(&worker));

    let differing: Vec<(Option<usize>, Option<usize>)> =
        (0..api.shared.len().max(worker.shared.len()))
            .filter(|&index| {
                api.shared.get(index).map(|(_, line)| line)
                    != worker.shared.get(index).map(|(_, line)| line)
            })
            .map(|index| {
                (
                    api.shared.get(index).map(|(number, _)| *number),
                    worker.shared.get(index).map(|(number, _)| *number),
                )
            })
            .collect();
    assert_eq!(
        differing,
        Vec::new(),
        "(service.yaml line, service-worker.yaml line) pairs that differ"
    );
    assert_eq!(
        api.role_and_tenants,
        ["      role: api", "      worker_tenants: []"]
    );
    assert_eq!(
        worker.role_and_tenants,
        [
            "      role: worker",
            "      worker_tenants:",
            "        - { tenant_id: a0000000-0000-4000-8000-000000000001, client_id: reports-worker-a, client_secret: \"${WORKER_A_CLIENT_SECRET}\" }",
            "        - { tenant_id: b0000000-0000-4000-8000-000000000002, client_id: reports-worker-b, client_secret: \"${WORKER_B_CLIENT_SECRET}\" }",
        ]
    );
}

/// A feed keeps the token it opened with for every later broker call, so the
/// api ends it at least 30 s before that token expires: in each committed
/// service file `feed_max_lifetime_secs <= accessTokenLifespan - 30`, with the
/// lifespan read from the committed realm.
#[test]
fn the_feed_lifetime_ends_at_least_30_seconds_before_the_realms_access_tokens() {
    let realm_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../deploy/compose/keycloak/realm.json");
    let realm = std::fs::read_to_string(&realm_path)
        .unwrap_or_else(|error| panic!("read {}: {error}", realm_path.display()));
    let realm: Value = serde_json::from_str(&realm)
        .unwrap_or_else(|error| panic!("parse {}: {error}", realm_path.display()));
    let Some(access_token_lifespan) = realm["accessTokenLifespan"].as_u64() else {
        panic!("no integer accessTokenLifespan in {}", realm_path.display());
    };
    let feed_lifetime = |role: Role| {
        let path = role.committed_path();
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        let values: Vec<&str> = text
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix("feed_max_lifetime_secs:"))
            .collect();
        let [value] = values.as_slice() else {
            panic!(
                "{}: feed_max_lifetime_secs lines {values:?}",
                path.display()
            );
        };
        value
            .trim()
            .parse::<u64>()
            .unwrap_or_else(|error| panic!("{}: {value:?}: {error}", path.display()))
    };
    let (api, worker) = (feed_lifetime(Role::Api), feed_lifetime(Role::Worker));

    assert_eq!((access_token_lifespan, api, worker), (300, 240, 240));
    for (role, lifetime) in [(Role::Api, api), (Role::Worker, worker)] {
        assert!(
            lifetime + 30 <= access_token_lifespan,
            "{role:?}: feed_max_lifetime_secs {lifetime} > accessTokenLifespan \
             {access_token_lifespan} - 30"
        );
    }
}

/// `check` loads the configuration and exits. It needs the platform secret, as
/// every process that loads these files does, and no worker secret, because
/// `check` expands no `${VAR}`.
#[tokio::test(flavor = "multi_thread")]
async fn the_committed_service_configurations_pass_check() {
    let binaries = Binaries::from_env();

    for role in [Role::Api, Role::Worker] {
        let finished = Service::check_committed(&binaries, role, PLATFORM_SECRET).await;

        assert_eq!(
            finished.status.code(),
            Some(0),
            "{role:?}: {}",
            finished.output.text()
        );
        for secret in [PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET] {
            assert_never_logged(secret, &finished.output.lines_for_leak_check());
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_role_fails_start_up_naming_the_key() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let topology = topology(&binaries, &idp, &bases, &policy);

    let finished = Service::run_to_exit(
        &topology,
        Role::Api,
        &Changes {
            env: vec![("APP__GEARS__REPORTS__CONFIG__ROLE", "x".to_owned())],
            unset: Vec::new(),
            line_edits: Vec::new(),
        },
    )
    .await;

    let lines = finished.output.redacted_lines();
    let named: Vec<&str> = lines
        .iter()
        .map(String::as_str)
        .filter(|line| line.contains("role must be `api` or `worker`"))
        .collect();
    assert_eq!(
        (finished.status.code(), named),
        (
            Some(1),
            vec!["    invalid config for gear 'reports': role must be `api` or `worker`"]
        ),
        "{}",
        finished.output.text()
    );
    let Some(refusal) = lines
        .iter()
        .position(|line| line.contains("role must be `api` or `worker`"))
    else {
        panic!("no refusal line");
    };
    assert_out_of_process_before(&lines, refusal, &flight_control.directory_endpoint());
    // The absence is a cross-check only: the console log writer can lose the
    // `registered with DirectoryService` line at exit, so its absence alone
    // proves nothing. The guards are structural: `Service::run_to_exit`
    // fails the test if a `/readyz` poll answers 200, and the refusal found
    // above is the start-up error `main` returns, raised before the
    // application group, and so its registration, can run.
    assert_eq!(position(&lines, "registered with DirectoryService"), None);
    assert_never_logged(PLATFORM_SECRET, &finished.output.lines_for_leak_check());
}

/// The committed worker file's first tenant (`worker_tenants[0]`) with the
/// nil UUID as its `tenant_id`: one more line of the copy, found by its text
/// up to the tenant id.
#[tokio::test(flavor = "multi_thread")]
async fn a_nil_worker_tenant_fails_start_up_naming_the_key() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let topology = topology(&binaries, &idp, &bases, &policy);

    let finished = Service::run_to_exit(
        &topology,
        Role::Worker,
        &Changes {
            env: Vec::new(),
            unset: Vec::new(),
            line_edits: vec![LineEdit {
                line_start: "        - { tenant_id: a0000000-0000-4000-8000-000000000001,",
                replacement: "        - { tenant_id: 00000000-0000-0000-0000-000000000000, \
                              client_id: reports-worker-a, \
                              client_secret: \"${WORKER_A_CLIENT_SECRET}\" }"
                    .to_owned(),
            }],
        },
    )
    .await;

    let lines = finished.output.redacted_lines();
    let named: Vec<&str> = lines
        .iter()
        .map(String::as_str)
        .filter(|line| line.contains("worker_tenants[0].tenant_id"))
        .collect();
    assert_eq!(
        (finished.status.code(), named),
        (
            Some(1),
            vec!["    worker_tenants[0].tenant_id is the nil UUID, which names no tenant"]
        ),
        "{}",
        finished.output.text()
    );
    let Some(refusal) = lines
        .iter()
        .position(|line| line.contains("worker_tenants[0].tenant_id"))
    else {
        panic!("no refusal line");
    };
    assert_out_of_process_before(&lines, refusal, &flight_control.directory_endpoint());
    // The absence is a cross-check only: the console log writer can lose the
    // `registered with DirectoryService` line at exit, so its absence alone
    // proves nothing. The guards are structural: `Service::run_to_exit`
    // fails the test if a `/readyz` poll answers 200, and the refusal found
    // above is the start-up error `main` returns, raised before the
    // application group, and so its registration, can run.
    assert_eq!(position(&lines, "registered with DirectoryService"), None);
    for secret in [PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET] {
        assert_never_logged(secret, &finished.output.lines_for_leak_check());
    }
}

/// The worker's file names `${WORKER_A_CLIENT_SECRET}`, expanded in the reports
/// gear's `init`: after the platform-registry publication, before any
/// registration in the Directory. A worker started without it (with
/// `WORKER_B_CLIENT_SECRET` set) stops there and names the variable.
#[tokio::test(flavor = "multi_thread")]
async fn an_unset_worker_client_secret_fails_start_up_naming_the_variable() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let topology = topology(&binaries, &idp, &bases, &policy);

    let finished = Service::run_to_exit(
        &topology,
        Role::Worker,
        &Changes {
            env: Vec::new(),
            unset: vec!["WORKER_A_CLIENT_SECRET"],
            line_edits: Vec::new(),
        },
    )
    .await;

    let text = finished.output.text();
    let named: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("WORKER_A_CLIENT_SECRET"))
        .collect();
    assert_eq!(
        (finished.status.code(), named),
        (
            Some(1),
            vec![
                "    variable expansion failed for gear 'reports': environment variable \
                 'WORKER_A_CLIENT_SECRET': environment variable not found"
            ]
        ),
        "{text}"
    );
    let lines = finished.output.redacted_lines();
    let Some(refusal) = lines
        .iter()
        .position(|line| line.contains("WORKER_A_CLIENT_SECRET"))
    else {
        panic!("no refusal line: {text}");
    };
    assert_out_of_process_before(&lines, refusal, &flight_control.directory_endpoint());
    // The absence is a cross-check only: the console log writer can lose the
    // `registered with DirectoryService` line at exit, so its absence alone
    // proves nothing. The guards are structural: `Service::run_to_exit`
    // fails the test if a `/readyz` poll answers 200, and the refusal found
    // above is the start-up error `main` returns, raised before the
    // application group, and so its registration, can run.
    assert_eq!(position(&lines, "registered with DirectoryService"), None);
    for secret in [PLATFORM_SECRET, WORKER_B_SECRET] {
        assert_never_logged(secret, &finished.output.lines_for_leak_check());
    }
}

/// The service publishes authn-resolver's and the OIDC plugin's documents
/// before any gear initializes. With a wrong secret flight-control's gateway
/// refuses the publication, a refusal the runtime does not retry, so the
/// application group never starts: the process, out of process up to the
/// refusal, logs why and exits before it registers in the Directory or answers
/// `/readyz` 200.
#[tokio::test(flavor = "multi_thread")]
async fn a_service_with_a_wrong_platform_secret_never_goes_ready() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let mut topology = topology(&binaries, &idp, &bases, &policy);
    topology.platform_secret = WRONG_SECRET;

    let finished = Service::run_to_exit(&topology, Role::Api, &Changes::default()).await;

    let text = finished.output.text();
    assert_eq!(finished.status.code(), Some(1), "{text}");
    // The error `main` returns, one line found by its first characters, is
    // also the refusal's position: the console log writer runs on its own
    // thread and can still hold the
    // `the application group did not start; stopping the process` line when
    // the process exits.
    let lines = finished.output.redacted_lines();
    let errors: Vec<(usize, &str)> = lines
        .iter()
        .map(String::as_str)
        .enumerate()
        .filter(|(_, line)| line.starts_with("Error: the application group did not start: "))
        .collect();
    let [(stopped_at, error)] = errors.as_slice() else {
        panic!(
            "{} start-up failure line(s), expected 1: {text}",
            errors.len()
        );
    };
    // The error names the first publisher refused, so only the refusal and
    // its reason are fixed.
    assert!(
        error.contains("GTS publication refused") && error.contains("[INTERNAL_AUTH_FAILED]"),
        "{text}"
    );
    assert_out_of_process_before(&lines, *stopped_at, &flight_control.directory_endpoint());
    // The absence is a cross-check only: the console log writer can lose the
    // `registered with DirectoryService` line at exit, so its absence alone
    // proves nothing. The guards are structural: `Service::run_to_exit`
    // fails the test if a `/readyz` poll answers 200, and the start-up
    // failure read above is the error `main` returns, raised before the
    // application group, and so its registration, can run.
    assert_eq!(position(&lines, "registered with DirectoryService"), None);
    for secret in [PLATFORM_SECRET, WRONG_SECRET] {
        assert_never_logged(secret, &finished.output.lines_for_leak_check());
        assert_never_logged(secret, &flight_control.output().lines_for_leak_check());
    }
}
