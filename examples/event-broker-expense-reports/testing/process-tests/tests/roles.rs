//! What each role of the reports service runs: the api role starts no
//! consumer; the worker role starts its tenant consumers and serves no report
//! route and no sign-in settings.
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
use reqwest::header::{CACHE_CONTROL, HeaderName, WWW_AUTHENTICATE};
use serde_json::{Value, json};

use common::{
    Binaries, BrokerTopology, Contract, EventBases, FlightControl, PLATFORM_SECRET, Policy, Role,
    RunningBroker, Service, Topology, WORKER_A_SECRET, WORKER_B_SECRET, assert_never_logged,
    json_body,
};

/// The bound on each request with its body, so a service that stops
/// answering fails the test instead of hanging it.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

const ROUTE: &str = "/reports/v1/reports";
const SIGN_IN_ROUTE: &str = "/reports/v1/sign-in";

/// Sent on every request, so the `trace_id` of an error body is this trace's.
const TRACE_PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

/// The lines only the worker role's start-up logs.
const WORKER_JOINED: &str = "worker joined its group";
const WORKER_READY: &str = "worker ready: every tenant consumer joined";
const SIGN_IN_REFUSED: &str = "worker service token refused by the identity provider";
const START_FAILED: &str = "worker start failed; trying again";

/// One answer: its status, every `WWW-Authenticate` value, every
/// `Cache-Control` value, and its JSON body.
type Answer = (StatusCode, Vec<String>, Vec<String>, Option<Value>);

/// `POST /reports/v1/reports` of in-bound amounts on `service` as `token`,
/// within [`REQUEST_BOUND`] and with [`TRACE_PARENT`].
async fn submit(service: &Service, token: &str) -> Answer {
    let request = client()
        .post(service.url(ROUTE))
        .json(&json!({ "travel_cents": 12000, "meals_cents": 3500 }));
    send(request, token).await
}

/// `GET /reports/v1/sign-in` on `service` as `token`, within
/// [`REQUEST_BOUND`] and with [`TRACE_PARENT`].
async fn read_sign_in(service: &Service, token: &str) -> Answer {
    send(client().get(service.url(SIGN_IN_ROUTE)), token).await
}

/// A client whose every request is bounded by [`REQUEST_BOUND`].
fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(REQUEST_BOUND)
        .build()
        .unwrap_or_else(|error| panic!("build the HTTP client: {error}"))
}

/// Sends `request` as `token` with [`TRACE_PARENT`] and reads its answer.
async fn send(request: reqwest::RequestBuilder, token: &str) -> Answer {
    let response = request
        .bearer_auth(token)
        .header("traceparent", TRACE_PARENT)
        .send()
        .await
        .unwrap_or_else(|error| panic!("send to the service: {error}"));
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

/// Both roles run on one broker. Once every tenant consumer joined, the
/// worker answers Alice's submission and her read of the sign-in settings
/// with the listener's 404 for a path no route serves. The api logs none of
/// the start-up lines the worker logged. That the api serves the routes is
/// proven in `routes` and `jwt_signin`.
#[tokio::test(flavor = "multi_thread")]
async fn the_api_role_starts_no_consumer_and_the_worker_role_serves_no_report_route() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let api = Service::start(&topology, Role::Api).await;
    let mut worker = Service::start(&topology, Role::Worker).await;
    // The worker answered `/readyz` 200, so every consumer has joined; this
    // waits until the captured output holds the line the checks below read.
    worker.wait_for_event(WORKER_READY).await;
    let alice = idp.token(TestClaims::of(Persona::Alice));

    let answer = submit(&worker, &alice).await;
    assert_eq!(
        answer,
        (
            StatusCode::NOT_FOUND,
            Vec::new(),
            Vec::new(),
            // The listener's answer for a path no route serves: axum's 404,
            // turned into a problem by the canonical error middleware.
            Some(json!({
                "type": "about:blank",
                "title": "Not Found",
                "status": 404,
                "detail": "Not Found",
                "instance": ROUTE,
                "trace_id": TRACE_ID,
                "context": {},
            }))
        )
    );
    let sign_in = read_sign_in(&worker, &alice).await;
    assert_eq!(
        sign_in,
        (
            StatusCode::NOT_FOUND,
            Vec::new(),
            Vec::new(),
            Some(json!({
                "type": "about:blank",
                "title": "Not Found",
                "status": 404,
                "detail": "Not Found",
                "instance": SIGN_IN_ROUTE,
                "trace_id": TRACE_ID,
                "context": {},
            }))
        )
    );

    // The worker logged its start-up lines, so their absence from the api's
    // output is the role's, not the harness's.
    let worker_lines = worker.output().redacted_lines();
    for message in [WORKER_JOINED, WORKER_READY] {
        assert_eq!(
            (message, common::events(&worker_lines, message).is_empty()),
            (message, false)
        );
    }
    let api_lines = api.output().redacted_lines();
    for message in [WORKER_JOINED, WORKER_READY, SIGN_IN_REFUSED, START_FAILED] {
        assert_eq!(
            (message, common::events(&api_lines, message)),
            (message, Vec::new())
        );
    }

    for output in [
        api.output(),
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
