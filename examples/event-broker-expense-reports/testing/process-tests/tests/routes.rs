//! The reports service's api role answers `POST /reports/v1/reports`: a user's
//! amounts become her report request, published to the running broker as that
//! user, and the answer names the report. Amounts out of bounds and bodies the
//! route cannot read get 400 or 415 and publish nothing; a caller the
//! broker refuses gets 403, and a caller whose tenant or subject is the nil
//! UUID 401 from authentication, and neither publishes anything; while the broker cannot be reached, a submission
//! gets a 503 with a generic body, and the cause is logged. Each published
//! request is read back as its tenant's worker reads it.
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

use std::time::Duration;

use event_broker_expense_reports_test_idp::{Persona, TestClaims, TestIdp};
use reqwest::StatusCode;
use reqwest::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderName, WWW_AUTHENTICATE};
use sea_orm::prelude::Uuid;
use serde_json::{Value, json};

use common::{
    Binaries, BrokerCalls, BrokerTopology, Contract, EventBases, FlightControl, PLATFORM_SECRET,
    Policy, Role, RunningBroker, Service, Topology, assert_never_logged, json_body,
};

/// The bound on each request with its body, so a service that stops
/// answering fails the test instead of hanging it.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

/// The longest a submission may take while the broker refuses connections:
/// the broker client does not retry a refused POST, so it answers well inside
/// this, and a client that waited for its own 10 s timeout would fail here.
const REFUSED_CONNECTION_BOUND: Duration = Duration::from_secs(5);

const ROUTE: &str = "/reports/v1/reports";

/// The line the api logs after the broker answered a publish.
const PUBLISHED: &str = "report request published";

/// The line the api logs when the broker cannot be reached.
const NOT_PUBLISHED_UNREACHABLE: &str =
    "report request not published: the event broker cannot be reached";

const REQUESTED: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~";
const REPORT_SUBJECT_TYPE: &str = "gts.fabrikam.finance.reports.report.v1~";
const REPORT_RESOURCE: &str = "gts.fabrikam.finance.reports.report.v1~";

/// The example topic's partitions: the committed `event-broker.yaml` names no
/// count, so the broker gives it its built-in 8.
const PARTITIONS: u64 = 8;

/// Sent on every request, so the `trace_id` of an error body is this trace's.
const TRACE_PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

const TENANT_A: &str = "a0000000-0000-4000-8000-000000000001";
const ALICE: &str = "11000000-0000-4000-8000-000000000001";
const TENANT_B: &str = "b0000000-0000-4000-8000-000000000002";
const CARA: &str = "11000000-0000-4000-8000-000000000003";

/// The nil UUID: a tenant or subject that names no one.
const NIL: &str = "00000000-0000-0000-0000-000000000000";

/// The one challenge sent with a bearer authentication rejects (RFC 6750 §3.1).
const INVALID_TOKEN_CHALLENGE: &str = "Bearer error=\"invalid_token\"";

/// An amount above the bound that appears nowhere else, so a body that
/// echoed it would show it.
const PLANTED_AMOUNT: i64 = 7_314_159;

/// A token planted in a body that is not JSON, so an answer that quoted the
/// body would show it.
const PLANTED_TOKEN: &str = "XPLANTED7";

/// One answer of the api: its status, every `WWW-Authenticate` value, every
/// `Cache-Control` value, and its JSON body.
type Answer = (StatusCode, Vec<String>, Vec<String>, Option<Value>);

/// The calls a test makes to the api role, each request with its body within
/// [`REQUEST_BOUND`] and with [`TRACE_PARENT`].
struct ApiCalls<'a> {
    api: &'a Service,
    client: reqwest::Client,
}

impl<'a> ApiCalls<'a> {
    fn new(api: &'a Service) -> Self {
        Self {
            api,
            client: reqwest::Client::builder()
                .timeout(REQUEST_BOUND)
                .build()
                .unwrap_or_else(|error| panic!("build the HTTP client: {error}")),
        }
    }

    /// `POST /reports/v1/reports` with the JSON `body` as `token`.
    async fn submit(&self, token: &str, body: &Value) -> Answer {
        self.send(self.post().bearer_auth(token).json(body)).await
    }

    /// `POST /reports/v1/reports` with `body` as text of `content_type`, as
    /// `token`.
    async fn submit_text(&self, token: &str, content_type: &str, body: &str) -> Answer {
        self.send(
            self.post()
                .bearer_auth(token)
                .header(CONTENT_TYPE, content_type)
                .body(body.to_owned()),
        )
        .await
    }

    fn post(&self) -> reqwest::RequestBuilder {
        self.client
            .post(self.api.url(ROUTE))
            .header("traceparent", TRACE_PARENT)
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Answer {
        let response = request
            .send()
            .await
            .unwrap_or_else(|error| panic!("send to the api: {error}"));
        let values = |name: HeaderName| -> Vec<String> {
            response
                .headers()
                .get_all(name)
                .iter()
                .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
                .collect()
        };
        let (status, challenges, cache_control) = (
            response.status(),
            values(WWW_AUTHENTICATE),
            values(CACHE_CONTROL),
        );
        (status, challenges, cache_control, json_body(response).await)
    }
}

/// The `report_id` member of `answer`'s body, read back as the api minted
/// it: `null` when there is none, so the answer's assert shows what came.
fn report_id_of(answer: &Answer) -> Value {
    answer
        .3
        .as_ref()
        .map_or(Value::Null, |body| body["report_id"].clone())
}

/// `report_id` as text, checked to be a version-7 UUID.
fn version_7(report_id: &Value) -> String {
    let Some(text) = report_id.as_str() else {
        panic!("a report id: {report_id}");
    };
    let parsed = Uuid::parse_str(text).unwrap_or_else(|error| panic!("{text:?}: {error}"));
    assert_eq!(parsed.get_version_num(), 7, "{text}");
    text.to_owned()
}

/// The report request `tenant`'s worker reads for `owner`'s report
/// `report_id`, as the broker stored it at `sequence` of its partition: the
/// members the api's builder mints or stamps, and the broker's partition and
/// `sequence_time`, are read back from `frame`.
fn stored_request(
    frame: &Value,
    (tenant, owner): (&str, &str),
    report_id: &str,
    sequence: u64,
    (travel, meals): (u64, u64),
) -> Value {
    let read_back = |member: &str| frame["payload"][member].clone();
    json!({
        "kind": "event",
        "payload": {
            "id": read_back("id"),
            "type": REQUESTED,
            "subject_tenant": tenant,
            "source": "reports-api",
            "subject": report_id,
            "subject_type": REPORT_SUBJECT_TYPE,
            "subject_owner": owner,
            "occurred_at": read_back("occurred_at"),
            "trace_parent": null,
            "data": { "travel_cents": travel, "meals_cents": meals },
            "partition": read_back("partition"),
            "sequence": sequence,
            "sequence_time": read_back("sequence_time"),
        },
    })
}

/// Checks that `frame`'s event is on one of the topic's partitions: the
/// request type is partitioned by its minted `/id`, so on any of them.
fn partition_of(frame: &Value) {
    let Some(partition) = frame["payload"]["partition"].as_u64() else {
        panic!("a partition: {frame}");
    };
    assert!(partition < PARTITIONS, "{frame}");
}

/// Alice, in tenant A, and then Cara, in tenant B, each submit two amounts:
/// the api answers each 202 with a new version-7 report id and logs each
/// publish with the caller's tenant and id and the broker's outcome. Each
/// tenant's worker reads its tenant's requests from the earliest offset:
/// exactly one, its own user's, with her amounts, the report id as its subject
/// and the api as its source, then nothing but a heartbeat. Neither request
/// is in the other tenant.
#[tokio::test(flavor = "multi_thread")]
async fn a_submission_is_published_as_the_users_own_request_and_answered_202() {
    let binaries = &Binaries::from_env();
    let idp = &TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(binaries, idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(binaries, idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(binaries, idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(binaries, idp, &contract, &policy)).await;
    let topology = Topology::new(binaries, idp, &bases, &policy).with_running_broker(&broker);
    let mut api = Service::start(&topology, Role::Api).await;
    let calls = ApiCalls::new(&api);
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let cara = idp.token(TestClaims::of(Persona::Cara));
    let worker_a = idp.token(TestClaims::of(Persona::WorkerA));
    let worker_b = idp.token(TestClaims::of(Persona::WorkerB));

    let submitted = calls
        .submit(
            &alice,
            &json!({ "travel_cents": 12000, "meals_cents": 3500 }),
        )
        .await;
    let alice_report = report_id_of(&submitted);
    assert_eq!(
        submitted,
        (
            StatusCode::ACCEPTED,
            Vec::new(),
            Vec::new(),
            Some(json!({ "report_id": alice_report }))
        )
    );
    let alice_report = version_7(&alice_report);

    let submitted = calls
        .submit(&cara, &json!({ "travel_cents": 8000, "meals_cents": 1200 }))
        .await;
    let cara_report = report_id_of(&submitted);
    assert_eq!(
        submitted,
        (
            StatusCode::ACCEPTED,
            Vec::new(),
            Vec::new(),
            Some(json!({ "report_id": cara_report }))
        )
    );
    let cara_report = version_7(&cara_report);
    drop(calls);

    let published = api
        .wait_for_events_by(PUBLISHED, 2, tokio::time::Instant::now() + REQUEST_BOUND)
        .await;
    let [alice_published, cara_published] = published.as_slice() else {
        panic!("two publish lines: {published:?}");
    };
    // The event ids are the api builder's: read back from the lines.
    let (alice_event, cara_event) = (
        alice_published["event_id"].clone(),
        cara_published["event_id"].clone(),
    );
    assert_eq!(
        published,
        [
            json!({
                "message": PUBLISHED,
                "tenant": TENANT_A,
                "owner": ALICE,
                "event_type": REQUESTED,
                "event_id": alice_event,
                "outcome": "Persisted",
            }),
            json!({
                "message": PUBLISHED,
                "tenant": TENANT_B,
                "owner": CARA,
                "event_type": REQUESTED,
                "event_id": cara_event,
                "outcome": "Persisted",
            }),
        ]
    );

    let broker_calls = BrokerCalls::new(&broker);
    let mut requests = broker_calls
        .read_from_earliest(&worker_a, REQUESTED, "entire_tenant")
        .await;
    let (kind, alice_request) = requests.next_after_heartbeats(REQUEST_BOUND).await;
    assert_eq!(
        (kind.as_str(), &alice_request),
        (
            "event",
            &stored_request(
                &alice_request,
                (TENANT_A, ALICE),
                &alice_report,
                1,
                (12000, 3500)
            )
        )
    );
    partition_of(&alice_request);
    assert_eq!(alice_request["payload"]["id"], alice_event);
    // Stored events come first and the broker sends a heartbeat on a stream
    // idle for 5 s, 5 s inside `REQUEST_BOUND`: a second request, Cara's
    // included, would be this frame.
    let (kind, idle) = requests.next(REQUEST_BOUND).await;
    assert_eq!(
        (kind.as_str(), &idle),
        (
            "heartbeat",
            &json!({ "kind": "heartbeat", "at": idle["at"] })
        ),
    );

    let mut requests = broker_calls
        .read_tenant_from_earliest(&worker_b, TENANT_B, REQUESTED, "entire_tenant")
        .await;
    let (kind, cara_request) = requests.next_after_heartbeats(REQUEST_BOUND).await;
    // A partition's sequence counts every tenant's events: Cara's request is
    // the second on Alice's partition, the first on any other.
    let cara_sequence =
        if cara_request["payload"]["partition"] == alice_request["payload"]["partition"] {
            2
        } else {
            1
        };
    assert_eq!(
        (kind.as_str(), &cara_request),
        (
            "event",
            &stored_request(
                &cara_request,
                (TENANT_B, CARA),
                &cara_report,
                cara_sequence,
                (8000, 1200)
            )
        )
    );
    partition_of(&cara_request);
    assert_eq!(cara_request["payload"]["id"], cara_event);
    // As in tenant A: a second request, Alice's included, would be this frame.
    let (kind, idle) = requests.next(REQUEST_BOUND).await;
    assert_eq!(
        (kind.as_str(), &idle),
        (
            "heartbeat",
            &json!({ "kind": "heartbeat", "at": idle["at"] })
        ),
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

/// Each amount out of 1..=1,000,000 cents gets a 400 naming its field and the
/// bound, an amount the body lacks or holds as anything but a JSON integer a
/// 400 naming its field and the rule, never the value; a body that is not
/// JSON gets the extractor's 400 and a body that is not `application/json`
/// its 415, neither quoting a submitted value. None of them publishes: Alice's
/// in-bound submission after them is the only request tenant A's worker reads.
#[tokio::test(flavor = "multi_thread")]
async fn an_amount_out_of_bounds_or_a_malformed_body_is_refused_with_400() {
    let binaries = &Binaries::from_env();
    let idp = &TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(binaries, idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(binaries, idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(binaries, idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(binaries, idp, &contract, &policy)).await;
    let topology = Topology::new(binaries, idp, &bases, &policy).with_running_broker(&broker);
    let api = Service::start(&topology, Role::Api).await;
    let calls = ApiCalls::new(&api);
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let worker_a = idp.token(TestClaims::of(Persona::WorkerA));

    // A problem with one field violation, as each refused body below gets.
    let refused = |status: u16, resource: &str, field: &str, description: &str, reason: &str| {
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
            "title": "Invalid Argument",
            "status": status,
            "detail": "Request validation failed",
            "instance": ROUTE,
            "trace_id": TRACE_ID,
            "context": {
                "resource_type": resource,
                "field_violations": [{
                    "field": field,
                    "description": description,
                    "reason": reason,
                }],
            },
        })
    };
    let out_of_range = |field: &str| {
        let description = format!("{field} must be from 1 to 1000000 cents");
        refused(400, REPORT_RESOURCE, field, &description, "OUT_OF_RANGE")
    };
    let amounts = [
        ("travel_cents", 0, 3500),
        ("travel_cents", 1_000_001, 3500),
        ("travel_cents", -1, 3500),
        ("travel_cents", PLANTED_AMOUNT, 3500),
        ("meals_cents", 12000, 0),
        ("meals_cents", 12000, 1_000_001),
        ("meals_cents", 12000, PLANTED_AMOUNT),
        // Both out of bounds: travel is checked first.
        ("travel_cents", 0, 0),
    ];
    for (field, travel, meals) in amounts {
        let answer = calls
            .submit(
                &alice,
                &json!({ "travel_cents": travel, "meals_cents": meals }),
            )
            .await;
        assert!(
            !format!("{answer:?}").contains(&PLANTED_AMOUNT.to_string()),
            "{answer:?}"
        );
        assert_eq!(
            ((travel, meals), answer),
            (
                (travel, meals),
                (
                    StatusCode::BAD_REQUEST,
                    Vec::new(),
                    Vec::new(),
                    Some(out_of_range(field))
                )
            )
        );
    }

    // Bodies whose amounts the handler cannot read, and bodies the route's
    // JSON extractor refuses before the handler runs.
    let bodies = [
        (
            "no meals_cents",
            "application/json",
            r#"{"travel_cents":12000}"#,
            StatusCode::BAD_REQUEST,
            refused(
                400,
                REPORT_RESOURCE,
                "meals_cents",
                "meals_cents is required",
                "REQUIRED",
            ),
        ),
        (
            "travel_cents a string",
            "application/json",
            r#"{"travel_cents":"12000","meals_cents":3500}"#,
            StatusCode::BAD_REQUEST,
            refused(
                400,
                REPORT_RESOURCE,
                "travel_cents",
                "travel_cents must be a whole number of cents",
                "INVALID_TYPE",
            ),
        ),
        (
            "travel_cents a fraction",
            "application/json",
            r#"{"travel_cents":1.5,"meals_cents":3500}"#,
            StatusCode::BAD_REQUEST,
            refused(
                400,
                REPORT_RESOURCE,
                "travel_cents",
                "travel_cents must be a whole number of cents",
                "INVALID_TYPE",
            ),
        ),
        (
            "not JSON",
            "application/json",
            r#"{"travel_cents": XPLANTED7, "meals_cents": 1}"#,
            StatusCode::BAD_REQUEST,
            refused(
                400,
                "gts.cf.core.http.request.v1~",
                "body",
                "Failed to parse the request body as JSON: travel_cents: expected value at line 1 \
                 column 18",
                "json_syntax_error",
            ),
        ),
        (
            "text/plain",
            "text/plain",
            r#"{"travel_cents":12000,"meals_cents":3500}"#,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            refused(
                415,
                "gts.cf.core.http.request.v1~",
                "body",
                "Expected request with `Content-Type: application/json`",
                "missing_json_content_type",
            ),
        ),
    ];
    for (case, content_type, body, status, problem) in bodies {
        let answer = calls.submit_text(&alice, content_type, body).await;
        assert!(!format!("{answer:?}").contains(PLANTED_TOKEN), "{answer:?}");
        assert_eq!(
            (case, answer),
            (case, (status, Vec::new(), Vec::new(), Some(problem)))
        );
    }

    let canary = calls
        .submit(
            &alice,
            &json!({ "travel_cents": 1, "meals_cents": 1_000_000 }),
        )
        .await;
    let report_id = report_id_of(&canary);
    assert_eq!(
        canary,
        (
            StatusCode::ACCEPTED,
            Vec::new(),
            Vec::new(),
            Some(json!({ "report_id": report_id }))
        )
    );
    let report_id = version_7(&report_id);

    let broker_calls = BrokerCalls::new(&broker);
    let mut requests = broker_calls
        .read_from_earliest(&worker_a, REQUESTED, "entire_tenant")
        .await;
    let (kind, request) = requests.next_after_heartbeats(REQUEST_BOUND).await;
    assert_eq!(
        (kind.as_str(), &request),
        (
            "event",
            &stored_request(&request, (TENANT_A, ALICE), &report_id, 1, (1, 1_000_000))
        )
    );
    partition_of(&request);
    // A heartbeat follows on a stream idle for 5 s: a refused body stored
    // after all would be this frame.
    let (kind, idle) = requests.next(REQUEST_BOUND).await;
    assert_eq!(
        (kind.as_str(), &idle),
        (
            "heartbeat",
            &json!({ "kind": "heartbeat", "at": idle["at"] })
        ),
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

/// Tenant A's worker may not publish a report request (the example's policy
/// lets only the owner publish one): the api answers 403 with its own body,
/// not the broker's. Alice with a nil tenant, and Alice with a nil subject,
/// are refused at authentication (401 `AUTHN_FAILED`): the OIDC plugin does not
/// accept a token naming no caller. Alice's own submission first succeeds, and
/// it is the only request stored.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_submission_gets_403_and_a_caller_without_identity_401() {
    let binaries = &Binaries::from_env();
    let idp = &TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(binaries, idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(binaries, idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(binaries, idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(binaries, idp, &contract, &policy)).await;
    let topology = Topology::new(binaries, idp, &bases, &policy).with_running_broker(&broker);
    let api = Service::start(&topology, Role::Api).await;
    let calls = ApiCalls::new(&api);
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let worker_a = idp.token(TestClaims::of(Persona::WorkerA));
    let amounts = json!({ "travel_cents": 12000, "meals_cents": 3500 });

    let canary = calls.submit(&alice, &amounts).await;
    let report_id = report_id_of(&canary);
    assert_eq!(
        canary,
        (
            StatusCode::ACCEPTED,
            Vec::new(),
            Vec::new(),
            Some(json!({ "report_id": report_id }))
        )
    );
    let report_id = version_7(&report_id);

    let denied = |reason: &str| {
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
            "title": "Permission Denied",
            "status": 403,
            "detail": "You do not have permission to perform this operation",
            "instance": ROUTE,
            "trace_id": TRACE_ID,
            "context": {
                "reason": reason,
                "resource_type": REPORT_RESOURCE,
            },
        })
    };
    let refused = calls.submit(&worker_a, &amounts).await;
    assert_eq!(
        refused,
        (
            StatusCode::FORBIDDEN,
            Vec::new(),
            Vec::new(),
            Some(denied(
                "the event broker refused to publish this report request as the caller"
            ))
        )
    );

    let nil = || -> Uuid {
        NIL.parse()
            .unwrap_or_else(|error| panic!("parse the nil UUID: {error}"))
    };
    let nil_callers = [
        (
            "nil tenant",
            idp.token(TestClaims::of(Persona::Alice).tenant(nil())),
        ),
        (
            "nil subject",
            idp.token(TestClaims::of(Persona::Alice).subject_text(NIL)),
        ),
    ];
    for (caller, token) in nil_callers {
        let answer = calls.submit(&token, &amounts).await;
        assert_eq!(
            (caller, answer),
            (
                caller,
                (
                    StatusCode::UNAUTHORIZED,
                    vec![INVALID_TOKEN_CHALLENGE.to_owned()],
                    Vec::new(),
                    Some(json!({
                        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
                        "title": "Unauthenticated",
                        "status": 401,
                        "detail": "Authentication required",
                        "instance": ROUTE,
                        "trace_id": TRACE_ID,
                        "context": { "reason": "AUTHN_FAILED" },
                    }))
                )
            )
        );
    }

    let broker_calls = BrokerCalls::new(&broker);
    let mut requests = broker_calls
        .read_from_earliest(&worker_a, REQUESTED, "entire_tenant")
        .await;
    let (kind, request) = requests.next_after_heartbeats(REQUEST_BOUND).await;
    assert_eq!(
        (kind.as_str(), &request),
        (
            "event",
            &stored_request(&request, (TENANT_A, ALICE), &report_id, 1, (12000, 3500))
        )
    );
    partition_of(&request);
    // A heartbeat follows on a stream idle for 5 s: a refused request stored
    // after all would be this frame.
    let (kind, idle) = requests.next(REQUEST_BOUND).await;
    assert_eq!(
        (kind.as_str(), &idle),
        (
            "heartbeat",
            &json!({ "kind": "heartbeat", "at": idle["at"] })
        ),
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

/// With the broker stopped, Alice's submission gets 503 with the generic
/// body, within [`REFUSED_CONNECTION_BOUND`]; the api logs the cause with the
/// tenant and the owner, and the body says nothing of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_submission_while_the_broker_is_down_gets_the_generic_503() {
    let binaries = &Binaries::from_env();
    let idp = &TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(binaries, idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(binaries, idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(binaries, idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(binaries, idp, &contract, &policy)).await;
    let topology = Topology::new(binaries, idp, &bases, &policy).with_running_broker(&broker);
    let mut api = Service::start(&topology, Role::Api).await;
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let broker_lines = broker.output().lines_for_leak_check();
    // Holds the broker's home and port until the test ends.
    let _stopped = broker.stop_keeping_home().await;

    let calls = ApiCalls::new(&api);
    let started = tokio::time::Instant::now();
    let answer = calls
        .submit(
            &alice,
            &json!({ "travel_cents": 12000, "meals_cents": 3500 }),
        )
        .await;
    let took = started.elapsed();
    assert_eq!(
        answer,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Vec::new(),
            Vec::new(),
            Some(json!({
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.service_unavailable.v1~",
                "title": "Service Unavailable",
                "status": 503,
                "detail": "Service temporarily unavailable",
                "instance": ROUTE,
                "trace_id": TRACE_ID,
                "context": {},
            }))
        )
    );
    assert!(took < REFUSED_CONNECTION_BOUND, "{took:?}");
    drop(calls);

    let unreachable = api.wait_for_event(NOT_PUBLISHED_UNREACHABLE).await;
    assert_eq!(
        unreachable,
        json!({
            "message": NOT_PUBLISHED_UNREACHABLE,
            "tenant": TENANT_A,
            "owner": ALICE,
            // The broker client's transport error, with the HTTP client's
            // own text for a refused connection.
            "error": "the event broker cannot be reached: transport: Transport error: client \
                      error (Connect)",
        })
    );

    assert_never_logged(PLATFORM_SECRET, &broker_lines);
    for output in [
        api.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}
