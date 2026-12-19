//! The policy process (the example's authorization plane) with flight-control: it
//! registers in the Directory, publishes its plugin instance to the platform
//! registry, answers `evaluate` only with the platform credential, and never
//! goes ready with a wrong platform secret.
//!
//! A test goes to the target of the process it asserts; past about 25 tests, split by subject.

#[expect(
    dead_code,
    reason = "the harness serves every process-tests target; this target starts only \
              flight-control and the policy, so the items for the others are unused here"
)]
#[expect(
    unused_imports,
    reason = "the harness serves every process-tests target; this target starts only \
              flight-control and the policy, so the items for the others are unused here"
)]
mod common;

use std::time::{Duration, SystemTime};

use event_broker_expense_reports_test_idp::{Persona, TestClaims, TestIdp};
use serde_json::{Value, json};
use toolkit_gts::gts_id;
use toolkit_security::constants::INTERNAL_TOKEN_HEADER;
use types_registry_sdk::{Entity, EntityKind, GtsId, LifecycleStatus, Origin, Ownership};

use common::{
    Binaries, FlightControl, PLATFORM_SECRET, Policy, WRONG_SECRET, assert_never_logged, json_body,
};

/// The bound one evaluate call waits for its answer: the harness's poll
/// bound, `common::process::POLL_BOUND`, mirrored here because `common/mod.rs`
/// does not re-export it.
const POLL_BOUND: Duration = Duration::from_secs(2);

/// The policy's plugin instance, as the plugin gear publishes it.
const INSTANCE_ID: &str = gts_id!(
    "gts.cf.toolkit.plugins.plugin.v1~cf.core.authz_resolver.plugin.v1~fabrikam.finance.expense_pdp.plugin.v1"
);

/// Every instance of the authz-resolver plugin type.
const PLUGIN_INSTANCES: &str =
    gts_id!("gts.cf.toolkit.plugins.plugin.v1~cf.core.authz_resolver.plugin.v1~*");

/// Sent on every `evaluate`, so the `trace_id` of an error body is this
/// trace's.
const TRACE_PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

const TENANT_A: &str = "a0000000-0000-4000-8000-000000000001";
const TENANT_B: &str = "b0000000-0000-4000-8000-000000000002";
const ALICE: &str = "11000000-0000-4000-8000-000000000001";
const CARA: &str = "11000000-0000-4000-8000-000000000003";

/// The broker's tenant gate for a publish in tenant A, as it asks it for the
/// employee `subject` of `tenant`.
fn tenant_gate_in_a(subject: &str, tenant: &str) -> Value {
    json!({
        "subject": {
            "id": subject,
            "type": "gts.fabrikam.finance.reports.employee.v1~",
            "properties": { "tenant_id": tenant },
        },
        "action": { "name": "produce" },
        "resource": {
            "type": "gts.cf.core.events.request.v1~",
            "properties": { "owner_tenant_id": TENANT_A },
        },
        "context": {
            "tenant_context": {
                "mode": "root_only",
                "root_id": TENANT_A,
                "barrier_mode": "respect",
            },
            "token_scopes": [],
            "require_constraints": false,
            "capabilities": [],
            "supported_properties": ["owner_tenant_id"],
        },
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn the_policy_registers_in_the_directory_as_authz_resolver() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let mut policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;

    let registered = policy
        .wait_for_event("registered with DirectoryService")
        .await;
    assert_eq!(registered["gear"], "authz-resolver", "{registered}");
    let Some(instance) = registered["instance"].as_str() else {
        panic!("the registration names its instance: {registered}");
    };

    let alice = idp.token(TestClaims::of(Persona::Alice));
    let gears = flight_control
        .gears_once_healthy(&alice, "authz-resolver")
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
            "grpc-hub",
            "oidc-authn-plugin",
            "service-discovery",
            "types-registry",
        ]
    );
    let [authz_resolver] = gears
        .iter()
        .filter(|gear| gear["name"] == "authz-resolver")
        .collect::<Vec<_>>()[..]
    else {
        panic!("one authz-resolver in {gears:?}");
    };
    assert_eq!(
        *authz_resolver,
        json!({
            "name": "authz-resolver",
            "version": "0.1.0",
            "capabilities": [],
            "dependencies": [],
            "deployment_mode": "out_of_process",
            "instances": [{
                "instance_id": instance,
                "version": "0.1.0",
                "state": "healthy",
                "grpc_services": {},
            }],
        })
    );

    assert_never_logged(
        PLATFORM_SECRET,
        &flight_control.output().lines_for_leak_check(),
    );
    assert_never_logged(PLATFORM_SECRET, &policy.output().lines_for_leak_check());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_policy_publishes_its_plugin_instance_to_the_platform_registry() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let started = SystemTime::now();
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;

    let items = flight_control
        .list_entities(PLUGIN_INSTANCES, EntityKind::Instance)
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
    let Ok(expected_id) = GtsId::try_new(INSTANCE_ID) else {
        panic!("{INSTANCE_ID} is an id");
    };
    assert_eq!(gts_uuid, expected_id.to_uuid());
    assert_eq!(gts_id, expected_id);
    assert_eq!(kind, EntityKind::Instance);
    assert_eq!(lifecycle_status, LifecycleStatus::Active);
    assert_eq!(ownership, Ownership::Global);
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
            "id": INSTANCE_ID,
            "vendor": "expense-reports",
            "priority": 100,
            "properties": {},
        }))
    );
    assert_eq!(resolved_schema, None);
    assert_eq!(effective_traits, None);
    assert_eq!(effective_traits_schema, None);
    assert_eq!(provenance, None);

    assert_never_logged(
        PLATFORM_SECRET,
        &flight_control.output().lines_for_leak_check(),
    );
    assert_never_logged(PLATFORM_SECRET, &policy.output().lines_for_leak_check());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_policy_answers_evaluate_only_with_the_platform_credential() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let mut policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let client = reqwest::Client::builder()
        .timeout(POLL_BOUND)
        .build()
        .unwrap_or_else(|error| panic!("build the HTTP client: {error}"));
    let evaluate = policy.url("/authz-resolver/v1/evaluate");

    let allowed = client
        .post(&evaluate)
        .header(INTERNAL_TOKEN_HEADER, PLATFORM_SECRET)
        .header("traceparent", TRACE_PARENT)
        .json(&tenant_gate_in_a(ALICE, TENANT_A))
        .send()
        .await
        .unwrap_or_else(|error| panic!("evaluate for Alice: {error}"));
    assert_eq!(allowed.status(), reqwest::StatusCode::OK);
    assert_eq!(
        json_body(allowed).await,
        Some(json!({
            "decision": true,
            "context": { "constraints": [{ "predicates": [
                { "op": "eq", "property": "owner_tenant_id", "value": TENANT_A }
            ] }] }
        }))
    );
    let selected = policy
        .wait_for_event("Selected authz_resolver plugin instance")
        .await;
    assert_eq!(selected["plugin_gts_id"], INSTANCE_ID, "{selected}");

    // Cara is of tenant B; the request still names tenant A.
    let denied = client
        .post(&evaluate)
        .header(INTERNAL_TOKEN_HEADER, PLATFORM_SECRET)
        .header("traceparent", TRACE_PARENT)
        .json(&tenant_gate_in_a(CARA, TENANT_B))
        .send()
        .await
        .unwrap_or_else(|error| panic!("evaluate for Cara: {error}"));
    assert_eq!(denied.status(), reqwest::StatusCode::OK);
    assert_eq!(
        json_body(denied).await,
        Some(json!({ "decision": false, "context": { "constraints": [] } }))
    );

    let alice = idp.token(TestClaims::of(Persona::Alice));
    let bearer_only = client
        .post(&evaluate)
        .bearer_auth(&alice)
        .header("traceparent", TRACE_PARENT)
        .json(&tenant_gate_in_a(ALICE, TENANT_A))
        .send()
        .await
        .unwrap_or_else(|error| panic!("evaluate with Alice's bearer: {error}"));
    assert_eq!(bearer_only.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(
        json_body(bearer_only).await,
        Some(json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
            "title": "Unauthenticated",
            "status": 401,
            "detail": "Authentication required",
            "instance": "/authz-resolver/v1/evaluate",
            "trace_id": TRACE_ID,
            "context": { "reason": "MISSING_INTERNAL_TOKEN" },
        }))
    );

    let mixed = client
        .post(&evaluate)
        .bearer_auth(&alice)
        .header(INTERNAL_TOKEN_HEADER, PLATFORM_SECRET)
        .header("traceparent", TRACE_PARENT)
        .json(&tenant_gate_in_a(ALICE, TENANT_A))
        .send()
        .await
        .unwrap_or_else(|error| panic!("evaluate with both credentials: {error}"));
    assert_eq!(mixed.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(
        json_body(mixed).await,
        Some(json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
            "title": "Unauthenticated",
            "status": 401,
            "detail": "Authentication required",
            "instance": "/authz-resolver/v1/evaluate",
            "trace_id": TRACE_ID,
            "context": { "reason": "MIXED_CREDENTIALS" },
        }))
    );

    let wrong_token = client
        .post(&evaluate)
        .header(INTERNAL_TOKEN_HEADER, WRONG_SECRET)
        .header("traceparent", TRACE_PARENT)
        .json(&tenant_gate_in_a(ALICE, TENANT_A))
        .send()
        .await
        .unwrap_or_else(|error| panic!("evaluate with a wrong token: {error}"));
    assert_eq!(wrong_token.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(
        json_body(wrong_token).await,
        Some(json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
            "title": "Unauthenticated",
            "status": 401,
            "detail": "Authentication required",
            "instance": "/authz-resolver/v1/evaluate",
            "trace_id": TRACE_ID,
            "context": { "reason": "INTERNAL_AUTH_FAILED" },
        }))
    );

    assert_never_logged(WRONG_SECRET, &policy.output().lines_for_leak_check());
    assert_never_logged(PLATFORM_SECRET, &policy.output().lines_for_leak_check());
}

/// The publication with a wrong secret is refused by flight-control's
/// gateway, a refusal the runtime does not retry, so the application group
/// never starts: the process logs why and exits before it registers in the
/// Directory or answers `/readyz` 200.
#[tokio::test(flavor = "multi_thread")]
async fn a_policy_with_a_wrong_platform_secret_never_goes_ready() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;

    let finished = Policy::run_to_exit(&binaries, &flight_control, WRONG_SECRET).await;

    assert_eq!(
        finished.status.code(),
        Some(1),
        "{}",
        finished.output.text()
    );
    // The error `main` returns, one line found by its first characters: the
    // console log writer runs on its own thread and can still hold the
    // `the application group did not start; stopping the process` line when
    // the process exits.
    let lines = finished.output.redacted_lines();
    let errors: Vec<&str> = lines
        .iter()
        .map(String::as_str)
        .filter(|line| line.starts_with("Error: the application group did not start: "))
        .collect();
    let [error] = errors.as_slice() else {
        panic!(
            "{} start-up failure line(s), expected 1: {}",
            errors.len(),
            finished.output.text()
        );
    };
    // The error names the first publisher refused, so only the refusal and
    // its reason are fixed.
    assert!(
        error.contains("GTS publication refused") && error.contains("[INTERNAL_AUTH_FAILED]"),
        "{error}"
    );
    // The absence is a cross-check only: the console log writer can lose the
    // `registered with DirectoryService` line at exit, so its absence alone
    // proves nothing. The guards are structural: `Policy::run_to_exit` fails
    // the test if a `/readyz` poll answers 200, and the start-up failure
    // line read above is the error `main` returns, raised before the
    // application group, and so its registration, can run.
    assert_eq!(
        finished.output.event("registered with DirectoryService"),
        None
    );
    for secret in [PLATFORM_SECRET, WRONG_SECRET] {
        assert_never_logged(secret, &finished.output.lines_for_leak_check());
        assert_never_logged(secret, &flight_control.output().lines_for_leak_check());
    }
}
