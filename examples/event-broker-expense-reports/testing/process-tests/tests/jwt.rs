//! What the stock broker refuses before it publishes, registers or joins
//! anything: tokens the OIDC plugin does not accept, each with its whole 401
//! body, and callers whose tenant or subject is the nil UUID, each with its
//! whole 403 body. The same calls with a good token succeed first, so a broker
//! that refuses everything fails there.
//!
//! The broker runs out of process after both jobs, with the policy running:
//! it authenticates each token through the OIDC plugin it finds in
//! flight-control's registry and asks the policy process over REST for every
//! decision. Its listener sends no `WWW-Authenticate` challenge with a 401, as
//! a note there says (`libs/toolkit-http-middleware/src/auth.rs:575-580`), so
//! every answer asserts an empty list of challenges. No answer carries
//! `Cache-Control` either: the problem response sets none
//! (libs/toolkit-canonical-errors/src/problem.rs:739-762), so every answer
//! asserts an empty list.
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

use std::time::{Duration, SystemTime};

use event_broker_expense_reports_test_idp::{Persona, TestClaims, TestIdp};
use reqwest::StatusCode;
use reqwest::header::{CACHE_CONTROL, HeaderName, WWW_AUTHENTICATE};
use serde_json::{Value, json};
use toolkit_gts::gts_id;

use common::{
    Binaries, BrokerTopology, Contract, EventBases, FlightControl, PLATFORM_SECRET, Policy,
    RunningBroker, assert_never_logged, json_body, redact,
};

/// The bound on each request with its body, so a broker that stops answering
/// fails the test instead of hanging it.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

const TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1");
const REQUESTED: &str =
    gts_id!("gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~");
const READY: &str = gts_id!("gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~");
const REPORT_SUBJECT_TYPE: &str = gts_id!("gts.fabrikam.finance.reports.report.v1~");

/// The example topic's partitions: the committed `event-broker.yaml` names no
/// count, so the broker gives it its built-in 8.
const PARTITIONS: u32 = 8;

/// What the broker puts before the uuid of an anonymous consumer group's id.
const GROUP_ID_PREFIX: &str = gts_id!("gts.cf.core.events.consumer_group.v1~");

/// Sent on every request, so the `trace_id` of an error body is this trace's.
const TRACE_PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

const TENANT_A: &str = "a0000000-0000-4000-8000-000000000001";
const ALICE: &str = "11000000-0000-4000-8000-000000000001";
const WORKER_A: &str = "22000000-0000-4000-8000-000000000001";

/// The nil UUID: a tenant or subject that names no one.
const NIL: &str = "00000000-0000-0000-0000-000000000000";

/// One answer of the broker: its status, every `WWW-Authenticate` value, every
/// `Cache-Control` value, and its body.
type Answer<B> = (StatusCode, Vec<String>, Vec<String>, B);

/// The calls a test makes to the running broker, each request with its body
/// within [`REQUEST_BOUND`] and with [`TRACE_PARENT`].
struct Calls<'a> {
    broker: &'a RunningBroker,
    client: reqwest::Client,
}

impl<'a> Calls<'a> {
    fn new(broker: &'a RunningBroker) -> Self {
        Self {
            broker,
            client: reqwest::Client::builder()
                .timeout(REQUEST_BOUND)
                .build()
                .unwrap_or_else(|error| panic!("build the HTTP client: {error}")),
        }
    }

    /// A publish of a report request Alice owns, as `token`.
    fn request_report(&self, token: &str, event_id: &str) -> reqwest::RequestBuilder {
        self.post(
            "/event-broker/v1/events",
            token,
            &json!({
                "id": event_id,
                "type": REQUESTED,
                "subject_tenant": TENANT_A,
                "source": "process-tests",
                "subject": "f3000000-0000-4000-8000-000000000001",
                "subject_type": REPORT_SUBJECT_TYPE,
                "subject_owner": ALICE,
                "occurred_at": "2026-11-20T10:00:00Z",
                "data": { "travel_cents": 12000, "meals_cents": 3500 },
            }),
        )
    }

    /// A publish, as a worker makes it, that Alice's report in tenant A is
    /// ready, as `token`.
    fn report_ready(&self, token: &str, event_id: &str) -> reqwest::RequestBuilder {
        self.post(
            "/event-broker/v1/events",
            token,
            &json!({
                "id": event_id,
                "type": READY,
                "subject_tenant": TENANT_A,
                "source": "process-tests",
                "subject": "f4000000-0000-4000-8000-000000000001",
                "subject_type": REPORT_SUBJECT_TYPE,
                "subject_owner": ALICE,
                "occurred_at": "2026-11-20T10:00:00Z",
                "data": { "report_id": "f4000000-0000-4000-8000-000000000001" },
            }),
        )
    }

    /// A chained producer's registration, as `token`.
    fn register_producer(&self, token: &str) -> reqwest::RequestBuilder {
        self.post(
            "/event-broker/v1/producers",
            token,
            &json!({ "mode": "chained", "client_agent": "process-tests" }),
        )
    }

    /// A new anonymous consumer group, as `token`.
    fn create_group(&self, token: &str) -> reqwest::RequestBuilder {
        self.post(
            "/event-broker/v1/consumer-groups",
            token,
            &json!({ "client_agent": "process-tests" }),
        )
    }

    /// A JOIN of `group_id` reading tenant A's report requests, as `token`.
    fn join(&self, token: &str, group_id: &str) -> reqwest::RequestBuilder {
        self.post(
            "/event-broker/v1/subscriptions",
            token,
            &json!({
                "consumer_group": group_id,
                "client_agent": "process-tests",
                "interests": [{
                    "topic": TOPIC,
                    "subject_tenant": TENANT_A,
                    "ownership_filter": "entire_tenant",
                    "types": [REQUESTED],
                }],
            }),
        )
    }

    /// `POST path` with `body` as `token`, with [`TRACE_PARENT`].
    fn post(&self, path: &str, token: &str, body: &Value) -> reqwest::RequestBuilder {
        self.client
            .post(self.broker.url(path))
            .bearer_auth(token)
            .header("traceparent", TRACE_PARENT)
            .json(body)
    }

    /// Sends `request`: the answer with its body as redacted text ([`redact`]),
    /// for a call that succeeds with an empty body.
    async fn send_text(&self, request: reqwest::RequestBuilder) -> Answer<String> {
        let response = Self::send(request).await;
        let (status, challenges, cache_control) = Self::head(&response);
        let body = response
            .text()
            .await
            .unwrap_or_else(|error| panic!("read the broker's answer: {error}"));
        (status, challenges, cache_control, redact(&body))
    }

    /// Sends `request`: the answer with its JSON body ([`json_body`]). A call
    /// accepted by mistake answers 2xx (a stored publish with an empty body),
    /// so it fails the same assert as a wrong refusal.
    async fn send_json(&self, request: reqwest::RequestBuilder) -> Answer<Option<Value>> {
        let response = Self::send(request).await;
        let (status, challenges, cache_control) = Self::head(&response);
        (status, challenges, cache_control, json_body(response).await)
    }

    async fn send(request: reqwest::RequestBuilder) -> reqwest::Response {
        request
            .send()
            .await
            .unwrap_or_else(|error| panic!("send to the broker: {error}"))
    }

    /// The status, every `WWW-Authenticate` value and every `Cache-Control`
    /// value of `response`, read before its body.
    fn head(response: &reqwest::Response) -> (StatusCode, Vec<String>, Vec<String>) {
        let values = |name: HeaderName| -> Vec<String> {
            response
                .headers()
                .get_all(name)
                .iter()
                .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
                .collect()
        };
        (
            response.status(),
            values(WWW_AUTHENTICATE),
            values(CACHE_CONTROL),
        )
    }
}

/// Whether `text` is a UUID in its lowercase hyphenated form: 36 characters,
/// hyphens at 8, 13, 18 and 23, lowercase hex elsewhere.
fn is_uuid_text(text: &str) -> bool {
    text.len() == 36
        && text.char_indices().all(|(index, character)| {
            if [8, 13, 18, 23].contains(&index) {
                character == '-'
            } else {
                matches!(character, '0'..='9' | 'a'..='f')
            }
        })
}

/// Each token the OIDC plugin refuses gets a 401 at the broker port with its
/// whole body and no challenge: expired 600 s ago (past the 60 s leeway),
/// issued by an identity provider the broker does not trust, another audience,
/// no tenant, a subject that is not a UUID, and a key the JWKS does not hold.
/// Alice's own token publishes first, so a broker that refuses everything
/// fails there.
#[tokio::test(flavor = "multi_thread")]
async fn every_bent_token_is_refused_at_the_broker() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    // Never handed to any process: the issuer the broker does not trust.
    let foreign = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let topology = BrokerTopology::new(&binaries, &idp, &contract, &policy);
    let broker = RunningBroker::start(&topology).await;
    let calls = Calls::new(&broker);

    let canary = calls
        .send_text(calls.request_report(
            &idp.token(TestClaims::of(Persona::Alice)),
            "e3000000-0000-4000-8000-000000000001",
        ))
        .await;
    assert_eq!(
        canary,
        (StatusCode::ACCEPTED, Vec::new(), Vec::new(), String::new())
    );

    let alice = || TestClaims::of(Persona::Alice);
    // Each case's plugin error below becomes the authn resolver's
    // `Unauthorized`, which the listener maps to `AUTHN_FAILED`.
    let bent = [
        // `TokenExpired`.
        (
            "expired",
            idp.token(alice().expires_at(SystemTime::now() - Duration::from_secs(600))),
            "e3000000-0000-4000-8000-000000000002",
        ),
        // `UntrustedIssuer`.
        (
            "foreign issuer",
            foreign.token(alice()),
            "e3000000-0000-4000-8000-000000000003",
        ),
        // `InvalidAudience`.
        (
            "another audience",
            idp.token(alice().audience("other-service")),
            "e3000000-0000-4000-8000-000000000004",
        ),
        // A missing `tenant_id` claim.
        (
            "no tenant",
            idp.token(alice().without_tenant()),
            "e3000000-0000-4000-8000-000000000005",
        ),
        // An invalid subject id.
        (
            "subject not a uuid",
            idp.token(alice().subject_text("not-a-uuid")),
            "e3000000-0000-4000-8000-000000000006",
        ),
        // `KidNotFound`.
        (
            "unknown key",
            idp.token(alice().unknown_key()),
            "e3000000-0000-4000-8000-000000000007",
        ),
    ];
    for (case, token, event_id) in bent {
        let (status, challenges, cache_control, body) = calls
            .send_json(calls.request_report(&token, event_id))
            .await;
        assert_eq!(
            (case, status, challenges, cache_control, body),
            (
                case,
                StatusCode::UNAUTHORIZED,
                Vec::new(),
                Vec::new(),
                Some(json!({
                    "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
                    "title": "Unauthenticated",
                    "status": 401,
                    "detail": "Authentication required",
                    "instance": "/event-broker/v1/events",
                    "trace_id": TRACE_ID,
                    "context": { "reason": "AUTHN_FAILED" },
                }))
            )
        );
    }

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

/// The OIDC plugin accepts a nil `tenant_id` or `sub`, as any UUID; the
/// broker never acts for such a caller. Publish and producer registration are
/// refused by the example's policy (registration has no identity check of its
/// own in the broker), JOIN by the broker's identity check before any read.
/// Worker-a's own token makes the same calls first and each succeeds.
#[tokio::test(flavor = "multi_thread")]
async fn a_nil_tenant_or_subject_is_never_accepted_at_the_broker() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let topology = BrokerTopology::new(&binaries, &idp, &contract, &policy);
    let broker = RunningBroker::start(&topology).await;
    let calls = Calls::new(&broker);
    let worker = idp.token(TestClaims::of(Persona::WorkerA));

    let published = calls
        .send_text(calls.report_ready(&worker, "e4000000-0000-4000-8000-000000000001"))
        .await;
    assert_eq!(
        published,
        (StatusCode::ACCEPTED, Vec::new(), Vec::new(), String::new())
    );

    let registered = calls.send_json(calls.register_producer(&worker)).await;
    // The producer id is the broker's; it is read back, not predicted.
    let Some(producer_id) = registered
        .3
        .as_ref()
        .and_then(|body| body["id"].as_str())
        .map(str::to_owned)
    else {
        panic!("register a producer: {registered:?}");
    };
    assert!(is_uuid_text(&producer_id), "{producer_id}");
    assert_eq!(
        registered,
        (
            StatusCode::CREATED,
            Vec::new(),
            Vec::new(),
            Some(json!({
                "id": producer_id,
                "mode": "chained",
                "client_agent": "process-tests",
            }))
        )
    );

    let group = calls.send_json(calls.create_group(&worker)).await;
    // The group's `id` and `created_at` are the broker's, read back.
    let (Some(Value::String(group_id)), Some(group_created_at)) = (
        group.3.as_ref().map(|body| body["id"].clone()),
        group.3.as_ref().map(|body| body["created_at"].clone()),
    ) else {
        panic!("create a group: {group:?}");
    };
    assert!(group_id.starts_with(GROUP_ID_PREFIX), "{group_id}");
    assert_eq!(
        group,
        (
            StatusCode::CREATED,
            Vec::new(),
            Vec::new(),
            Some(json!({
                "id": group_id,
                "kind": "anonymous",
                "tenant": TENANT_A,
                "owner_principal": WORKER_A,
                "description": null,
                "created_at": group_created_at,
            }))
        )
    );

    let joined = calls.send_json(calls.join(&worker, &group_id)).await;
    // The subscription's `id` and `created_at` are the broker's, read back.
    let (Some(subscription_id), Some(join_created_at)) = (
        joined.3.as_ref().map(|body| body["id"].clone()),
        joined.3.as_ref().map(|body| body["created_at"].clone()),
    ) else {
        panic!("join the group: {joined:?}");
    };
    let assigned: Vec<_> = (0..PARTITIONS)
        .map(|partition| json!({ "topic": TOPIC, "partition": partition }))
        .collect();
    assert_eq!(
        joined,
        (
            StatusCode::CREATED,
            Vec::new(),
            Vec::new(),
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
                "created_at": join_created_at,
            }))
        )
    );

    // Publish and registration: the policy denies a nil caller before any
    // rule, so the broker's domain error is `Forbidden` with
    // `TenantIdNotAuthorized`.
    let denied_by_policy = |instance: &str| {
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
            "title": "Permission Denied",
            "status": 403,
            "detail": "You do not have permission to perform this operation",
            "instance": instance,
            "trace_id": TRACE_ID,
            "context": {
                "reason": "access denied by policy",
                "resource_type": "gts.cf.core.events.request.v1~",
            },
        })
    };
    // JOIN: the broker's identity check, `Forbidden` with
    // `TenantIdNotAuthorized`, before any PDP call.
    let no_identity = json!({
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
        "title": "Permission Denied",
        "status": 403,
        "detail": "You do not have permission to perform this operation",
        "instance": "/event-broker/v1/subscriptions",
        "trace_id": TRACE_ID,
        "context": {
            "reason": "the caller has no identity: its subject or tenant is the nil UUID",
            "resource_type": "gts.cf.core.events.request.v1~",
        },
    });

    let nil_callers = [
        (
            "nil tenant",
            idp.token(
                TestClaims::of(Persona::WorkerA).tenant(
                    NIL.parse()
                        .unwrap_or_else(|error| panic!("parse the nil UUID: {error}")),
                ),
            ),
            "e4000000-0000-4000-8000-000000000002",
        ),
        (
            "nil subject",
            idp.token(TestClaims::of(Persona::WorkerA).subject_text(NIL)),
            "e4000000-0000-4000-8000-000000000003",
        ),
    ];
    for (caller, token, event_id) in nil_callers {
        let (status, challenges, cache_control, body) =
            calls.send_json(calls.report_ready(&token, event_id)).await;
        assert_eq!(
            (caller, "publish", status, challenges, cache_control, body),
            (
                caller,
                "publish",
                StatusCode::FORBIDDEN,
                Vec::new(),
                Vec::new(),
                Some(denied_by_policy("/event-broker/v1/events"))
            )
        );

        let (status, challenges, cache_control, body) =
            calls.send_json(calls.register_producer(&token)).await;
        assert_eq!(
            (caller, "register", status, challenges, cache_control, body),
            (
                caller,
                "register",
                StatusCode::FORBIDDEN,
                Vec::new(),
                Vec::new(),
                Some(denied_by_policy("/event-broker/v1/producers"))
            )
        );

        let (status, challenges, cache_control, body) =
            calls.send_json(calls.join(&token, &group_id)).await;
        assert_eq!(
            (caller, "join", status, challenges, cache_control, body),
            (
                caller,
                "join",
                StatusCode::FORBIDDEN,
                Vec::new(),
                Vec::new(),
                Some(no_identity.clone())
            )
        );
    }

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
