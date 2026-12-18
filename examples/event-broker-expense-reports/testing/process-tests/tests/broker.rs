//! The stock broker's one-shot `publish-gts` job with flight-control: it
//! publishes the event base types and exits 0; when flight-control refuses a
//! wrong platform secret, it publishes nothing and exits 1. Its committed
//! configuration passes `check`.
//!
//! The stock broker's `run`, after both jobs and with the policy running: it
//! registers in the Directory as `event-broker`, lists the example's contract
//! on its first call, authenticates through the plugin it finds in the
//! platform registry, and never goes ready with a wrong platform secret.
//!
//! The publish path: a user's request, authenticated by the OIDC plugin the
//! broker selects from flight-control's registry, admitted by the policy
//! process the broker asks over REST and checked against the contract the
//! service's job published, is stored and read back over the event stream.
//!
//! The broker through a flight-control outage: a running broker that never
//! selected its authentication plugin answers 503 while flight-control is
//! down and serves once it is restarted in place; a broker started while
//! flight-control is down waits at its publication, answering 503, and
//! becomes ready once it returns.
//!
//! A test goes to the target of the process it asserts; past about 25 tests, split by subject.

#[expect(
    dead_code,
    reason = "the harness serves every process-tests target; this target starts every \
              process but the reports service's server, so the items only that needs are \
              unused here"
)]
#[expect(
    unused_imports,
    reason = "the harness serves every process-tests target; this target starts every \
              process but the reports service's server, so the items only that needs are \
              unused here"
)]
mod common;

use std::collections::BTreeSet;
use std::time::{Duration, SystemTime};

use event_broker_expense_reports_test_idp::{Persona, TestClaims, TestIdp};
use serde_json::{Value, json};
use toolkit_gts::gts_id;
use types_registry_sdk::{
    Entity, EntityKind, GtsId, LifecycleStatus, Origin, Ownership, Provenance,
};

use common::{
    Binaries, Broker, BrokerTopology, Contract, EventBases, FlightControl, PLATFORM_SECRET, Policy,
    RunningBroker, START_BOUND, SseFrames, WRONG_SECRET, assert_never_logged, error_block, events,
    expected_document, json_body, position, publications_finished, redact, static_overrides,
};

/// The OIDC plugin's instance, as flight-control and the broker publish it.
const OIDC_INSTANCE_ID: &str = gts_id!(
    "gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~cf.builtin.oidc_authn_resolver.plugin.v1"
);

/// Every instance of the authn-resolver plugin type.
const AUTHN_PLUGIN_INSTANCES: &str =
    gts_id!("gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~*");

/// The example's topic, as the reports gear publishes it.
const TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1");

/// Sent on the calls a test asserts an error body of, so the `trace_id` of the
/// body is this trace's.
const TRACE_PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

/// The bound on each request with its body, each SSE frame and each wait for
/// the event, so a broker that stops answering fails the test instead of
/// hanging it.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

const REQUESTED: &str =
    gts_id!("gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~");
const REPORT_SUBJECT_TYPE: &str = gts_id!("gts.fabrikam.finance.reports.report.v1~");

/// The example topic's partitions: the committed `event-broker.yaml` names no
/// count, so the broker gives it its built-in 8.
const PARTITIONS: u32 = 8;

/// What the broker puts before the uuid of an anonymous consumer group's id.
const GROUP_ID_PREFIX: &str = gts_id!("gts.cf.core.events.consumer_group.v1~");

const TENANT_A: &str = "a0000000-0000-4000-8000-000000000001";
const ALICE: &str = "11000000-0000-4000-8000-000000000001";
const WORKER_A: &str = "22000000-0000-4000-8000-000000000001";

/// The event base types the broker gear declares, and any type derived from
/// them.
const EVENT_BASES: &str = gts_id!("gts.cf.core.events.*");

/// Each publisher's line of the broker's `publish-gts` report when
/// flight-control refuses the platform secret, in gear order.
const REFUSED_LINES: [&str; 3] = [
    "authn-resolver: refused: authn-resolver: GTS publication refused: authn-resolver: \
     publishing type schema gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~ \
     failed: failed_precondition; reconciliation stopped (read_failed) with 0 rejected and 1 \
     pending of 1 identifiers; gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~: \
     pending.refused (unauthenticated) [INTERNAL_AUTH_FAILED]: failed_precondition: Operation \
     precondition not met",
    "event-broker: refused: event-broker: GTS publication refused: event-broker: publishing \
     entities failed: failed_precondition; reconciliation stopped (read_failed) with 0 rejected \
     and 2 pending of 2 identifiers; gts.cf.core.events.event.v1~: pending.refused \
     (unauthenticated) [INTERNAL_AUTH_FAILED]; gts.cf.core.events.topic.v1~: pending.refused \
     (unauthenticated) [INTERNAL_AUTH_FAILED]: failed_precondition: Operation precondition not met",
    "oidc-authn-plugin: refused: oidc-authn-plugin: GTS publication refused: oidc-authn-plugin: \
     publishing instance \
     gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~cf.builtin.oidc_authn_resolver.plugin.v1 \
     failed: failed_precondition; reconciliation stopped (read_failed) with 0 rejected and 1 \
     pending of 1 identifiers; \
     gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~cf.builtin.oidc_authn_resolver.plugin.v1: \
     pending.refused (unauthenticated) [INTERNAL_AUTH_FAILED]: failed_precondition: Operation \
     precondition not met",
];

/// The broker's job publishes the GTS documents of every gear the broker
/// links and exits 0. The two event base types the broker gear declares are
/// then in flight-control's registry, each exactly as declared, so the event
/// types a service derives from them can be admitted: the harness runs the job
/// before it starts any service. Of the job's publication lines only
/// `publishing GTS manifests`, logged before any registry call, is asserted:
/// its report and `GTS publication complete` are its last lines, which the
/// console's non-blocking writer can still hold when the job exits.
#[tokio::test(flavor = "multi_thread")]
async fn the_broker_publishes_the_event_bases_before_any_service_starts() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let started = SystemTime::now();
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;

    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;

    let listed = flight_control
        .list_entities(EVENT_BASES, EntityKind::TypeSchema)
        .await;
    let read_at = SystemTime::now();
    let mut declared: Vec<(String, Value)> = event_broker_sdk::gts_declarations()
        .into_iter()
        .map(|(id, text)| {
            let document = serde_json::from_str(&text)
                .unwrap_or_else(|error| panic!("parse the declaration of {id}: {error}"));
            (id, document)
        })
        .collect();
    declared.sort_by(|a, b| a.0.cmp(&b.0));
    let ([event, topic], [(event_id, event_document), (topic_id, topic_document)]) =
        (listed.as_slice(), declared.as_slice())
    else {
        panic!("two bases listed and declared: {listed:?}, {declared:?}");
    };
    assert_eq!(
        [event_id.as_str(), topic_id.as_str()],
        [
            "gts.cf.core.events.event.v1~",
            "gts.cf.core.events.topic.v1~"
        ]
    );
    // The registry merges a type's traits schema into the draft its document
    // names, and fills each trait with its default.
    let expected = [
        (
            event_id,
            event_document,
            json!({ "allowed_subject_types": [], "partition_key": "/subject_tenant" }),
            expected_document("gts.cf.core.events.event.v1~.effective_traits_schema.json"),
        ),
        (
            topic_id,
            topic_document,
            json!({}),
            json!({ "$schema": "http://json-schema.org/draft-07/schema#" }),
        ),
    ];
    for (entity, (id, document, traits, traits_schema)) in [event, topic].into_iter().zip(expected)
    {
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
        let Ok(expected_id) = GtsId::try_new(id) else {
            panic!("{id} is an id");
        };
        assert_eq!(gts_id, expected_id);
        assert_eq!(gts_uuid, expected_id.to_uuid(), "{id}");
        assert_eq!(kind, EntityKind::TypeSchema, "{id}");
        assert_eq!(lifecycle_status, LifecycleStatus::Active, "{id}");
        assert_eq!(ownership, Ownership::Global, "{id}");
        // Set by the registry: the first revision, admitted during the test.
        let Some(Origin::Managed {
            resource_version,
            created_at,
            updated_at,
        }) = origin
        else {
            panic!("{id}: a managed origin: {origin:?}");
        };
        assert_eq!((resource_version, created_at), (1, updated_at), "{id}");
        assert!(
            created_at >= started && created_at <= read_at,
            "{id}: {created_at} within the test"
        );
        assert_eq!(content.as_ref(), Some(document), "{id}");
        // A base type refers to no other schema, so resolving it changes
        // nothing.
        assert_eq!(resolved_schema.as_ref(), Some(document), "{id}");
        assert_eq!(effective_traits, Some(traits), "{id}");
        assert_eq!(effective_traits_schema, Some(traits_schema), "{id}");
        assert_eq!(
            provenance,
            Some(Provenance {
                compatibility_check_skipped: false
            }),
            "{id}"
        );
    }

    let lines = bases.output().redacted_lines();
    assert_eq!(
        events(&lines, "publishing GTS manifests"),
        vec![json!({
            "message": "publishing GTS manifests",
            "publishers": 3,
            "registry": flight_control.url(""),
        })]
    );

    for lines in [bases.output(), flight_control.output()].map(common::Output::lines_for_leak_check)
    {
        assert_never_logged(PLATFORM_SECRET, &lines);
    }
}

/// Flight-control's gateway refuses every publisher's first call with a wrong
/// platform secret, a refusal the job does not retry: it exits 1 with a report
/// naming each publisher and why, and the registry holds no event base type.
#[tokio::test(flavor = "multi_thread")]
async fn a_broker_publish_with_a_wrong_platform_secret_fails() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;

    let finished = Broker::publish_gts(&binaries, &idp, &flight_control, WRONG_SECRET).await;

    let text = finished.output.text();
    assert_eq!(finished.status.code(), Some(1), "{text}");
    let lines = finished.output.redacted_lines();
    // The report, read from the error `main` returns, as one block of lines
    // found by its first line: the `GTS publication failed` log line carries
    // the same report, but the console's non-blocking writer can still hold it
    // when the job exits.
    let error = "Error: GTS publication failed:";
    let Some(start) = lines.iter().position(|line| line == error) else {
        panic!("no line {error:?}: {text}");
    };
    assert_eq!(
        error_block(&lines[start..]),
        [error, REFUSED_LINES[0], REFUSED_LINES[1], REFUSED_LINES[2]],
        "{text}"
    );
    assert_eq!(
        flight_control
            .list_entities(EVENT_BASES, EntityKind::TypeSchema)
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

/// `check` loads the committed file and validates the broker's composition
/// offline. It needs the platform secret, as every load of the file does.
#[tokio::test(flavor = "multi_thread")]
async fn the_committed_broker_configuration_passes_check() {
    let binaries = Binaries::from_env();

    let finished = Broker::check_committed(&binaries, PLATFORM_SECRET).await;

    assert_eq!(
        finished.status.code(),
        Some(0),
        "{}",
        finished.output.text()
    );
    assert_never_logged(PLATFORM_SECRET, &finished.output.lines_for_leak_check());
}

/// The broker's `run`, started after both jobs and with the policy running,
/// registers in the Directory as `event-broker`: flight-control lists it once,
/// out of process, with the one instance the registration names, healthy. It
/// reaches the registry and the PDP by their static endpoints, coordinates
/// through a cluster in its own process, and the harness sets only the named
/// variables on it.
#[tokio::test(flavor = "multi_thread")]
async fn the_event_broker_registers_in_the_directory_as_event_broker() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let mut broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;

    let registered = broker
        .wait_for_event("registered with DirectoryService")
        .await;
    assert_eq!(registered["gear"], "event-broker", "{registered}");
    let Some(instance) = registered["instance"].as_str() else {
        panic!("the registration names its instance: {registered}");
    };
    assert_eq!(
        *broker.variables(),
        BTreeSet::from(
            [
                "APP__LOGGING__DEFAULT__CONSOLE_FORMAT",
                "APP__OOP_HTTP__ADVERTISE_URI",
                "APP__OOP_HTTP__ALLOW_LOOPBACK_ADVERTISE",
                "APP__OOP_HTTP__INTERNAL_AUTH__SECRET",
                "APP__OOP_HTTP__LISTEN_ADDR",
                "APP__SERVER__HOME_DIR",
                "TOOLKIT_DIRECTORY_ENDPOINT",
            ]
            .map(str::to_owned)
        )
    );
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let gears = flight_control
        .gears_once_healthy(&alice, "event-broker")
        .await;
    let listed: Vec<&Value> = gears
        .as_array()
        .into_iter()
        .flatten()
        .filter(|gear| gear["name"] == "event-broker")
        .collect();
    let [event_broker] = listed[..] else {
        panic!("one event-broker in {gears}");
    };
    assert_eq!(
        *event_broker,
        json!({
            "name": "event-broker",
            "version": "0.5.2",
            "capabilities": [],
            "dependencies": [],
            "deployment_mode": "out_of_process",
            "instances": [{
                "instance_id": instance,
                "version": "0.5.2",
                "state": "healthy",
                "grpc_services": {},
            }],
        })
    );
    let pdp = format!("Some({:?})", policy.url(""));
    let registry = format!("Some({:?})", flight_control.url(""));
    // authn-resolver and event-broker each name the registry as a consumer and
    // as a publisher. The cluster SDK names the committed gRPC cluster endpoint
    // (no REST one); the in-memory cluster client wins, so it is never dialled.
    let expected = [
        ("authn-resolver", "types-registry", registry.as_str()),
        ("authn-resolver", "types-registry", registry.as_str()),
        ("cluster-sdk", "cluster", "None"),
        ("event-broker", "authz-resolver", pdp.as_str()),
        ("event-broker", "types-registry", registry.as_str()),
        ("event-broker", "types-registry", registry.as_str()),
        ("oidc-authn-plugin", "types-registry", registry.as_str()),
    ]
    .map(|(owner, dep, endpoint)| (owner.to_owned(), dep.to_owned(), endpoint.to_owned()));
    let lines = broker.output().redacted_lines();
    let mut overrides = static_overrides(&lines);
    overrides.sort();
    assert_eq!(overrides, expected);
    // The cluster runs in the broker's own process: each primitive the broker
    // resolves is validated at once, before its ingest outbox starts, so
    // before `RunningBroker::start` returns.
    let validated = |primitive: &str| {
        json!({ "message": "cluster resolve: validated inline",
                "profile": "event-broker", "primitive": primitive })
    };
    assert_eq!(
        events(&lines, "cluster resolve: validated inline"),
        ["cache", "leader_election", "lock"].map(validated)
    );
    for output in [
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// The broker's start-up load reads the contract the service's job published
/// before the broker started, so Alice's first calls, sent as soon as the
/// broker is ready and never repeated, list the three event types and the
/// topic, each as its registry document states it. Ready is the broker's own
/// readiness, its `ingest outbox pipeline started` line, which follows the
/// load, and not `/readyz` alone: `/readyz` can answer 200 from a healthcheck
/// report cached for 2 s before the broker's check ran. The margin: the broker
/// refreshes its specifications 60 s after that load at the earliest (the
/// default `specification_refresh_interval_secs`), and these calls come within
/// the start bound of 30 s after the process started, which precedes the load,
/// so only the start-up load can have put the contract there. The topic is
/// then provisioned on the event log in the broker's home directory, with the
/// 8 partitions the broker gives a topic its configuration names no count for.
#[tokio::test(flavor = "multi_thread")]
async fn the_event_broker_lists_the_contract_on_its_first_call() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let mut broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;

    let alice = idp.token(TestClaims::of(Persona::Alice));
    let client = reqwest::Client::builder()
        .timeout(REQUEST_BOUND)
        .build()
        .unwrap_or_else(|error| panic!("build the client: {error}"));
    let mut answers = Vec::new();
    for path in ["/event-broker/v1/event-types", "/event-broker/v1/topics"] {
        let response = client
            .get(broker.url(path))
            .bearer_auth(&alice)
            .send()
            .await
            .unwrap_or_else(|error| panic!("GET {path}: {error}"));
        answers.push((response.status(), json_body(response).await));
    }
    let event_type =
        |name: &str| format!("gts.cf.core.events.event.v1~fabrikam.finance.reports.{name}.v1~");
    let any_data = json!({ "type": ["object", "null"] });
    let cents =
        json!({ "type": "integer", "format": "uint32", "minimum": 1, "maximum": 1_000_000 });
    let page_info = json!({ "next_cursor": null, "prev_cursor": null, "limit": 25 });
    let event_types = json!({
        "items": [
            {
                "id": event_type("completed"),
                "topic": TOPIC,
                "description": "An expense report was completed in the tenant.",
                "allowed_subject_types": ["gts.fabrikam.finance.reports.activity.v1~"],
                "partition_key": "/subject_tenant",
                "data_schema": { "allOf": [any_data, {
                    "type": ["object", "null"], "additionalProperties": false,
                    "properties": {}, "required": [],
                }] },
            },
            {
                "id": event_type("ready"),
                "topic": TOPIC,
                "description": "A user's expense report is ready to read.",
                "allowed_subject_types": ["gts.fabrikam.finance.reports.report.v1~"],
                "partition_key": "/subject_tenant",
                "data_schema": { "allOf": [any_data, {
                    "type": "object", "additionalProperties": false,
                    "properties": { "report_id": { "type": "string", "format": "uuid" } },
                    "required": ["report_id"],
                }] },
            },
            {
                "id": event_type("requested"),
                "topic": TOPIC,
                "description": "A user submitted travel and meal amounts for an expense report.",
                "allowed_subject_types": ["gts.fabrikam.finance.reports.report.v1~"],
                "partition_key": "/id",
                "data_schema": { "allOf": [any_data, {
                    "type": "object", "additionalProperties": false,
                    "properties": { "travel_cents": cents, "meals_cents": cents },
                    "required": ["travel_cents", "meals_cents"],
                }] },
            },
        ],
        "page_info": page_info,
    });
    let topics = json!({
        "items": [{
            "id": TOPIC,
            "description": "Expense report processing, every tenant",
            "retention": null,
        }],
        "page_info": page_info,
    });
    assert_eq!(
        answers,
        [
            (reqwest::StatusCode::OK, Some(event_types)),
            (reqwest::StatusCode::OK, Some(topics)),
        ]
    );
    // The start waits for provisioning only up to a bound, so this line can
    // follow the broker's readiness: it is waited for.
    let provisioned = broker.wait_for_event("topic provisioned").await;
    assert_eq!(
        provisioned,
        json!({ "message": "topic provisioned", "topic": TOPIC,
                "log_id": provisioned["log_id"], "partitions": 8 })
    );
    for output in [
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// The broker authenticates Alice through the OIDC plugin it finds in the
/// platform registry: the plugin binds before the broker registers in the
/// Directory; the broker's own publication changed nothing, as each of its
/// three publishers found its documents up to date and the registry holds
/// that plugin's one instance as flight-control first published it; and her
/// first call answers 200, after which the broker logs the instance it
/// selected.
#[tokio::test(flavor = "multi_thread")]
async fn the_event_brokers_authn_plugin_is_bound_and_selected_through_the_remote_registry() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let started = SystemTime::now();
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let mut broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    broker
        .wait_for_event("registered with DirectoryService")
        .await;

    let lines = broker.output().redacted_lines();
    let bound = position(&lines, "oidc AuthN plugin admitted and bound");
    let registered = position(&lines, "registered with DirectoryService");
    let (Some(bound), Some(registered)) = (bound, registered) else {
        panic!("bound at {bound:?}, registered at {registered:?}");
    };
    assert!(
        bound < registered,
        "bound at {bound}, registered at {registered}"
    );
    for (publisher, desired) in [
        ("event-broker", 2),
        ("authn-resolver", 1),
        ("oidc-authn-plugin", 1),
    ] {
        let finished = publications_finished(&lines, publisher);
        let [(_, fields)] = finished.as_slice() else {
            panic!("one publication by {publisher}: {finished:?}");
        };
        let up_to_date = json!({ "message": "reconciliation finished",
            "log_kind": "reconcile_finished", "stop": "up_to_date",
            "elapsed_ms": fields["elapsed_ms"], "desired": desired, "admitted": desired,
            "rejected": 0, "pending": 0, "undecided": 0, "passes": 1 });
        assert_eq!(*fields, up_to_date, "{publisher}");
    }

    let items = flight_control
        .list_entities(AUTHN_PLUGIN_INSTANCES, EntityKind::Instance)
        .await;
    let read_at = SystemTime::now();
    let [entity] = items.as_slice() else {
        panic!("one plugin instance: {items:?}");
    };
    let Ok(expected_id) = GtsId::try_new(OIDC_INSTANCE_ID) else {
        panic!("{OIDC_INSTANCE_ID} is an id");
    };
    let Some(Origin::Managed { created_at, .. }) = entity.origin else {
        panic!("a managed origin: {:?}", entity.origin);
    };
    assert!(
        created_at >= started && created_at <= read_at,
        "{created_at} within the test"
    );
    // The first revision, never updated: the broker's equal publication,
    // after flight-control's and the broker job's, changed nothing.
    assert_eq!(
        *entity,
        Entity {
            gts_uuid: expected_id.to_uuid(),
            gts_id: expected_id,
            kind: EntityKind::Instance,
            lifecycle_status: LifecycleStatus::Active,
            ownership: Ownership::Global,
            origin: Some(Origin::Managed {
                resource_version: 1,
                created_at,
                updated_at: created_at,
            }),
            content: Some(json!({
                "id": OIDC_INSTANCE_ID,
                "vendor": "expense-reports",
                "priority": 100,
                "properties": {},
            })),
            resolved_schema: None,
            effective_traits: None,
            effective_traits_schema: None,
            provenance: None,
        }
    );

    let alice = idp.token(TestClaims::of(Persona::Alice));
    let client = reqwest::Client::builder()
        .timeout(REQUEST_BOUND)
        .build()
        .unwrap_or_else(|error| panic!("build the client: {error}"));
    let response = client
        .get(broker.url("/event-broker/v1/topics"))
        .bearer_auth(&alice)
        .send()
        .await
        .unwrap_or_else(|error| panic!("GET the topics: {error}"));
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let selected = broker
        .wait_for_event("Selected authn_resolver plugin instance")
        .await;
    assert_eq!(
        selected,
        json!({
            "message": "Selected authn_resolver plugin instance",
            "plugin_gts_id": OIDC_INSTANCE_ID,
        })
    );
    for output in [
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// Alice's token is checked by the OIDC plugin the broker selects from
/// flight-control's registry (her role from `sub_type`); the broker asks the
/// policy process over REST, which admits her publish of a request she owns
/// in her tenant; the broker checks `data` against the contract the service's
/// job published. Alice publishes first, so a refusal of her token or her
/// publish fails there. The stored event is then read back over SSE as tenant
/// A's worker, the role the policy lets read requests: its group seeks
/// `earliest` and the stream delivers what was published before it opened.
#[tokio::test(flavor = "multi_thread")]
async fn a_users_token_publishes_through_the_oidc_plugin_and_the_example_policy() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let client = reqwest::Client::builder()
        .timeout(REQUEST_BOUND)
        .build()
        .unwrap_or_else(|error| panic!("build the HTTP client: {error}"));
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let worker = idp.token(TestClaims::of(Persona::WorkerA));
    let event_id = "e1000000-0000-4000-8000-000000000001";
    let report_id = "f1000000-0000-4000-8000-000000000001";

    let publish = client
        .post(broker.url("/event-broker/v1/events"))
        .bearer_auth(&alice)
        .json(&json!({
            "id": event_id,
            "type": REQUESTED,
            "subject_tenant": TENANT_A,
            "source": "process-tests",
            "subject": report_id,
            "subject_type": REPORT_SUBJECT_TYPE,
            "subject_owner": ALICE,
            "occurred_at": "2026-11-20T10:00:00Z",
            "data": { "travel_cents": 12000, "meals_cents": 3500 },
        }))
        .send()
        .await
        .unwrap_or_else(|error| panic!("publish: {error}"));
    let status = publish.status();
    let body = publish
        .text()
        .await
        .unwrap_or_else(|error| panic!("read the publish answer: {error}"));
    assert_eq!(
        (status, redact(&body)),
        (reqwest::StatusCode::ACCEPTED, String::new())
    );

    let group = client
        .post(broker.url("/event-broker/v1/consumer-groups"))
        .bearer_auth(&worker)
        .json(&json!({ "client_agent": "process-tests" }))
        .send()
        .await
        .unwrap_or_else(|error| panic!("create a group: {error}"));
    let (status, group_body) = (group.status(), json_body(group).await);
    // The group's `id` and `created_at` are the broker's; they are read back,
    // not predicted.
    let Some(Value::String(group_id)) = group_body.as_ref().map(|body| body["id"].clone()) else {
        panic!("the group names its id: {status}, {group_body:?}");
    };
    assert!(group_id.starts_with(GROUP_ID_PREFIX), "{group_id}");
    let created_at = group_body.as_ref().map(|body| body["created_at"].clone());
    assert_eq!(
        (status, group_body),
        (
            reqwest::StatusCode::CREATED,
            Some(json!({
                "id": group_id,
                "kind": "anonymous",
                "tenant": TENANT_A,
                "owner_principal": WORKER_A,
                "description": null,
                "created_at": created_at,
            }))
        )
    );

    let join = client
        .post(broker.url("/event-broker/v1/subscriptions"))
        .bearer_auth(&worker)
        .json(&json!({
            "consumer_group": group_id,
            "client_agent": "process-tests",
            "interests": [{
                "topic": TOPIC,
                "subject_tenant": TENANT_A,
                "ownership_filter": "entire_tenant",
                "types": [REQUESTED],
            }],
        }))
        .send()
        .await
        .unwrap_or_else(|error| panic!("join the group: {error}"));
    let (status, join_body) = (join.status(), json_body(join).await);
    // The subscription's `id` and `created_at` are the broker's, read back.
    let Some(Value::String(subscription_id)) = join_body.as_ref().map(|body| body["id"].clone())
    else {
        panic!("the subscription names its id: {status}, {join_body:?}");
    };
    let created_at = join_body.as_ref().map(|body| body["created_at"].clone());
    let assigned: Vec<_> = (0..PARTITIONS)
        .map(|partition| json!({ "topic": TOPIC, "partition": partition }))
        .collect();
    assert_eq!(
        (status, join_body),
        (
            reqwest::StatusCode::CREATED,
            Some(json!({
                "id": subscription_id,
                "consumer_group": group_id,
                "client_agent": "process-tests",
                "interests": [{
                    "topic": TOPIC,
                    "subject_tenant": TENANT_A,
                    "ownership_filter": "entire_tenant",
                    "barrier_mode": "respect",
                    "types": [REQUESTED],
                    "filter": null,
                    "unmatched_types": [],
                }],
                "assigned": assigned,
                "topology_version": 1,
                "created_at": created_at,
            }))
        )
    );

    let earliest: Vec<_> = (0..PARTITIONS)
        .map(|partition| json!({ "partition": partition, "value": "earliest" }))
        .collect();
    let seek = client
        .post(broker.url(&format!(
            "/event-broker/v1/subscriptions/{subscription_id}:seek"
        )))
        .bearer_auth(&worker)
        .json(&json!({ "topology_version": 1, "positions": { TOPIC: earliest } }))
        .send()
        .await
        .unwrap_or_else(|error| panic!("seek: {error}"));
    let rewound: Vec<_> = (0..PARTITIONS)
        .map(|partition| json!({ "partition": partition, "value": 0 }))
        .collect();
    assert_eq!(
        (seek.status(), json_body(seek).await),
        (
            reqwest::StatusCode::OK,
            Some(json!({ "positions": { TOPIC: rewound } }))
        )
    );

    // A stream outlives any total timeout; each read waits at most the bound.
    let stream_client = reqwest::Client::builder()
        .read_timeout(REQUEST_BOUND)
        .build()
        .unwrap_or_else(|error| panic!("build the stream client: {error}"));
    let mut frames = SseFrames::open(
        stream_client
            .get(broker.url(&format!(
                "/event-broker/v1/events:sse?subscription={subscription_id}"
            )))
            .bearer_auth(&worker),
        REQUEST_BOUND,
    )
    .await;
    assert_eq!(frames.status(), reqwest::StatusCode::OK);
    let assigned: Vec<_> = (0..PARTITIONS)
        .map(|partition| {
            json!({ "topic": TOPIC, "partition": partition, "offset": 0, "last_examined": 0 })
        })
        .collect();
    assert_eq!(
        frames.next(REQUEST_BOUND).await,
        (
            "topology".to_owned(),
            json!({ "kind": "topology", "topology_version": 1, "assigned": assigned }),
        )
    );

    let (kind, event) = frames.next_after_heartbeats(REQUEST_BOUND).await;
    // `sequence_time` is the broker's clock; it is read back, not predicted.
    let sequence_time = event["payload"]["sequence_time"].clone();
    assert_eq!(
        (kind.as_str(), event),
        (
            "event",
            json!({
                "kind": "event",
                "payload": {
                    "id": event_id,
                    "type": REQUESTED,
                    "subject_tenant": TENANT_A,
                    "source": "process-tests",
                    "subject": report_id,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "data": { "travel_cents": 12000, "meals_cents": 3500 },
                    // The type's partition key is `/id`: the event id hashes to
                    // partition 3 of 8.
                    "partition": 3,
                    "sequence": 1,
                    "sequence_time": sequence_time,
                },
            }),
        )
    );
    for output in [
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// With a wrong platform secret, after both jobs ran with the right one,
/// flight-control refuses the broker's start-up publication, a refusal the
/// runtime does not retry, so the application group never starts: the process
/// exits 1 before it registers in the Directory or answers `/readyz` 200.
#[tokio::test(flavor = "multi_thread")]
async fn an_event_broker_with_a_wrong_platform_secret_never_goes_ready() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let topology = BrokerTopology {
        platform_secret: WRONG_SECRET,
        ..BrokerTopology::new(&binaries, &idp, &contract, &policy)
    };

    let finished = RunningBroker::run_to_exit(&topology).await;

    let text = finished.output.text();
    assert_eq!(finished.status.code(), Some(1), "{text}");
    // The error `main` returns, one block of lines found by its first line:
    // the console log writer runs on its own thread and can still hold the
    // `the application group did not start; stopping the process` line when
    // the process exits. The bootstrap error wraps the runtime's, which it
    // repeats as its cause, and no client cleanup failure follows it.
    let lines = finished.output.redacted_lines();
    let failed = "Error: OoP bootstrap failed: ";
    let starts: Vec<(usize, &str)> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| Some((index, line.strip_prefix(failed)?)))
        .collect();
    let [(start, refusal)] = starts[..] else {
        panic!(
            "{} bootstrap failure line(s), expected 1: {text}",
            starts.len()
        );
    };
    let block = error_block(&lines[start..]);
    let [_, blank, caused_by, cause] = block.as_slice() else {
        panic!("the report from line {start} is not its 4 lines: {text}");
    };
    assert!(
        refusal.starts_with("the application group did not start: "),
        "{text}"
    );
    assert_eq!(
        [blank.as_str(), caused_by.as_str(), cause.as_str()],
        ["", "Caused by:", format!("    {refusal}").as_str()],
        "{text}"
    );
    // The refusal names the first publisher refused, so only the refusal and
    // its reason are fixed.
    assert!(
        refusal.contains("GTS publication refused") && refusal.contains("[INTERNAL_AUTH_FAILED]"),
        "{text}"
    );
    // A cross-check only: the console log writer can lose the
    // `registered with DirectoryService` line at exit, so its absence alone
    // proves nothing. The guards are structural: `RunningBroker::run_to_exit`
    // fails the test if a `/readyz` poll answers 200, and the runtime publishes
    // the GTS manifest before any application gear's `init`
    // (`libs/toolkit-macros/src/gts_publication.rs:30-32`), so the refusal
    // stops the process before the broker's routes attach and its Directory
    // presence starts (`libs/toolkit/src/runtime/host_runtime.rs:2500-2505`).
    assert_eq!(position(&lines, "registered with DirectoryService"), None);
    for output in [
        &finished.output,
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        for secret in [PLATFORM_SECRET, WRONG_SECRET] {
            assert_never_logged(secret, &output.lines_for_leak_check());
        }
    }
}

/// With flight-control stopped after the broker went ready and before any
/// tenant call, the broker has never selected its authentication plugin, and
/// Alice's first call finds no registry to list it from: the broker answers 503
/// with `Retry-After: 5` and the authentication backend's Problem body, not a
/// 401, and logs that the backend is unavailable. The failed listing is not
/// cached, so once flight-control is restarted in place, her next call lists
/// the registry again, selects the OIDC plugin once and answers 200 with the
/// topic. Its authorization is the policy's first `evaluate`, which finds the
/// policy's plugin instance in the registry file kept across the restart.
#[tokio::test(flavor = "multi_thread")]
async fn a_broker_answers_503_while_flight_control_is_down_and_recovers_once_it_returns() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let mut broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let client = reqwest::Client::builder()
        .timeout(REQUEST_BOUND)
        .build()
        .unwrap_or_else(|error| panic!("build the client: {error}"));

    flight_control.stop().await;

    let down = client
        .get(broker.url("/event-broker/v1/topics"))
        .bearer_auth(&alice)
        .header("traceparent", TRACE_PARENT)
        .send()
        .await
        .unwrap_or_else(|error| panic!("GET the topics while flight-control is down: {error}"));
    let retry_after = down
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok());
    assert_eq!(
        (down.status(), retry_after),
        (reqwest::StatusCode::SERVICE_UNAVAILABLE, Some("5"))
    );
    assert_eq!(
        json_body(down).await,
        Some(json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.service_unavailable.v1~",
            "title": "Service Unavailable",
            "status": 503,
            "detail": "Service temporarily unavailable",
            "instance": "/event-broker/v1/topics",
            "trace_id": TRACE_ID,
            "context": { "retry_after_seconds": 5 },
        }))
    );
    let unavailable = "bearer token validation: authentication backend unavailable";
    assert_eq!(
        broker.wait_for_event(unavailable).await,
        json!({ "message": unavailable })
    );

    flight_control.restart().await;

    let up = client
        .get(broker.url("/event-broker/v1/topics"))
        .bearer_auth(&alice)
        .send()
        .await
        .unwrap_or_else(|error| panic!("GET the topics after the restart: {error}"));
    assert_eq!(up.status(), reqwest::StatusCode::OK);
    assert_eq!(
        json_body(up).await,
        Some(json!({
            "items": [{
                "id": TOPIC,
                "description": "Expense report processing, every tenant",
                "retention": null,
            }],
            "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 25 },
        }))
    );
    let selected = "Selected authn_resolver plugin instance";
    broker.wait_for_event(selected).await;
    let lines = broker.output().redacted_lines();
    assert_eq!(
        events(&lines, selected),
        [json!({ "message": selected, "plugin_gts_id": OIDC_INSTANCE_ID })]
    );
    let (Some(warned), Some(selected_at)) =
        (position(&lines, unavailable), position(&lines, selected))
    else {
        panic!("both lines are logged");
    };
    assert!(
        warned < selected_at,
        "unavailable at {warned}, selected at {selected_at}"
    );
    for output in [
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// Flight-control is stopped after both jobs ran and the policy started, and
/// the broker is started then. It binds its listener and holds at its GTS
/// publication, which retries a refused connection within its 120 s budget:
/// once it logged a retry, a tenant route answers 503 `starting` with
/// `Retry-After: 1`, as every route but the probes does before the broker's
/// routes attach, a `/readyz` poll answers 503, and the process still runs.
/// Once flight-control is restarted in place, the broker publishes and becomes
/// ready by its full wait within the start bound of flight-control being
/// back, and Alice's call answers 200 with the topic.
#[tokio::test(flavor = "multi_thread")]
async fn a_broker_started_while_flight_control_is_down_serves_once_it_returns() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let client = reqwest::Client::builder()
        .timeout(REQUEST_BOUND)
        .build()
        .unwrap_or_else(|error| panic!("build the client: {error}"));

    flight_control.stop().await;
    let launched = tokio::time::Instant::now();
    let mut broker =
        RunningBroker::launch(&BrokerTopology::new(&binaries, &idp, &contract, &policy));

    broker.wait_until_listening(launched + START_BOUND).await;
    broker
        .wait_for_event_by(
            "startup publication not admitted yet; retrying",
            launched + START_BOUND,
        )
        .await;
    let starting = client
        .get(broker.url("/event-broker/v1/topics"))
        .bearer_auth(&alice)
        .send()
        .await
        .unwrap_or_else(|error| panic!("GET the topics while flight-control is down: {error}"));
    let retry_after = starting
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok());
    assert_eq!(
        (starting.status(), retry_after),
        (reqwest::StatusCode::SERVICE_UNAVAILABLE, Some("1"))
    );
    let body = starting
        .text()
        .await
        .unwrap_or_else(|error| panic!("read the answer: {error}"));
    assert_eq!(redact(&body), "starting");
    let readyz = client
        .get(broker.url("/readyz"))
        .send()
        .await
        .unwrap_or_else(|error| panic!("GET /readyz while flight-control is down: {error}"));
    assert_eq!(readyz.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    broker.assert_running();

    flight_control.restart().await;
    let restarted = tokio::time::Instant::now();
    broker.wait_until_ready(restarted + START_BOUND).await;

    let served = client
        .get(broker.url("/event-broker/v1/topics"))
        .bearer_auth(&alice)
        .send()
        .await
        .unwrap_or_else(|error| panic!("GET the topics after the restart: {error}"));
    assert_eq!(served.status(), reqwest::StatusCode::OK);
    assert_eq!(
        json_body(served).await,
        Some(json!({
            "items": [{
                "id": TOPIC,
                "description": "Expense report processing, every tenant",
                "retention": null,
            }],
            "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 25 },
        }))
    );
    for output in [
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}
