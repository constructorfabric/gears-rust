//! What the reports service's api role refuses before its routes run: a
//! request with no bearer, and each token the OIDC plugin does not accept,
//! each with its whole 401 body. A good token is accepted first, so an api
//! that refuses everything fails there. The routes served without a token,
//! the page's sign-in settings and the page's two files, `GET /` and
//! `GET /app.js`, answer the same with no bearer, a good one and a bent one.
//!
//! The api role authenticates each token in its own process, through the
//! authn-resolver and the OIDC plugin it links. Its listener answers a
//! refused bearer with the same RFC 6750 challenge the gateway sends
//! (`authenticate_tenant_bearer` in `libs/toolkit-http-middleware/src/auth.rs`):
//! no bearer gets exactly `Bearer realm="api"`, a token the plugin rejects
//! exactly `Bearer error="invalid_token"`, and an accepted call none. No answer
//! carries `Cache-Control`, so every answer asserts an empty list of it.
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

use std::time::{Duration, SystemTime};

use event_broker_expense_reports_test_idp::{Persona, TestClaims, TestIdp};
use reqwest::StatusCode;
use reqwest::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderName, WWW_AUTHENTICATE};
use serde_json::{Value, json};

use common::{
    Binaries, BrokerTopology, Changes, Contract, EventBases, FlightControl, PLATFORM_SECRET,
    Policy, Role, RunningBroker, Service, Topology, assert_never_logged, json_body,
};

/// The bound on each request with its body, so a service that stops
/// answering fails the test instead of hanging it.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

const ROUTE: &str = "/reports/v1/reports";

/// The route the page reads its sign-in settings from.
const SIGN_IN_ROUTE: &str = "/reports/v1/sign-in";

/// The variable that sets the api's `page_dir` through the environment layer.
const PAGE_DIR_VARIABLE: &str = "APP__GEARS__REPORTS__CONFIG__PAGE_DIR";

/// The page's `index.html` the api is given.
const INDEX: &str = "<!doctype html><title>page fixture</title><script src=\"/app.js\"></script>";

/// The page's `app.js` the api is given.
const APP_JS: &str = "document.title = \"page fixture\";";

/// An authenticated route, read with no bearer to show that only the page's
/// routes are served without a token.
const TENANT_ACTIVITY_ROUTE: &str = "/reports/v1/tenant-activity";

/// Sent on every request, so the `trace_id` of an error body is this trace's.
const TRACE_PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

/// The one challenge sent with no bearer (RFC 6750 §3).
const MISSING_BEARER_CHALLENGE: &str = "Bearer realm=\"api\"";

/// The one challenge sent with a bearer the plugin rejects (RFC 6750 §3.1).
const INVALID_TOKEN_CHALLENGE: &str = "Bearer error=\"invalid_token\"";

/// One answer of the api: its status, every `WWW-Authenticate` value, every
/// `Cache-Control` value, and its JSON body.
type Answer = (StatusCode, Vec<String>, Vec<String>, Option<Value>);

/// `POST /reports/v1/reports` of fixed in-bound amounts on `api` with
/// `bearer`, within [`REQUEST_BOUND`] and with [`TRACE_PARENT`].
async fn submit(api: &Service, bearer: Bearer<'_>) -> Answer {
    let request = client()
        .post(api.url(ROUTE))
        .header("traceparent", TRACE_PARENT)
        .json(&json!({ "travel_cents": 12000, "meals_cents": 3500 }));
    send(request, bearer).await
}

/// `GET /reports/v1/sign-in` on `api` with `bearer`, within
/// [`REQUEST_BOUND`] and with [`TRACE_PARENT`].
async fn read_sign_in(api: &Service, bearer: Bearer<'_>) -> Answer {
    let request = client()
        .get(api.url(SIGN_IN_ROUTE))
        .header("traceparent", TRACE_PARENT);
    send(request, bearer).await
}

/// `GET path` on `api` with `bearer`, within [`REQUEST_BOUND`]: the status,
/// every `Content-Type` value and the whole body.
async fn read_page_file(
    api: &Service,
    path: &str,
    bearer: Bearer<'_>,
) -> (StatusCode, Vec<String>, Vec<u8>) {
    let request = client().get(api.url(path));
    let request = match bearer {
        Bearer::Token(token) => request.bearer_auth(token),
        Bearer::None => request,
    };
    let response = request
        .send()
        .await
        .unwrap_or_else(|error| panic!("send to the api: {error}"));
    let status = response.status();
    let content_types = response
        .headers()
        .get_all(CONTENT_TYPE)
        .iter()
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
        .collect();
    let body = response
        .bytes()
        .await
        .unwrap_or_else(|error| panic!("read the body of {path}: {error}"));
    (status, content_types, body.to_vec())
}

/// A client whose every request is bounded by [`REQUEST_BOUND`].
fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(REQUEST_BOUND)
        .build()
        .unwrap_or_else(|error| panic!("build the HTTP client: {error}"))
}

/// Sends `request` with `bearer` and reads its answer.
async fn send(request: reqwest::RequestBuilder, bearer: Bearer<'_>) -> Answer {
    let request = match bearer {
        Bearer::Token(token) => request.bearer_auth(token),
        Bearer::None => request,
    };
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

/// The `Authorization` a request carries.
#[derive(Clone, Copy)]
enum Bearer<'a> {
    Token(&'a str),
    None,
}

/// The api's 401 for `reason`.
fn unauthenticated(reason: &str) -> Value {
    json!({
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
        "title": "Unauthenticated",
        "status": 401,
        "detail": "Authentication required",
        "instance": ROUTE,
        "trace_id": TRACE_ID,
        "context": { "reason": reason },
    })
}

/// A request with no `Authorization` gets a 401, and so does each token the
/// OIDC plugin refuses: expired 600 s ago (past the 60 s leeway), issued by an
/// identity provider the api does not trust, another audience, no tenant, a
/// subject that is not a UUID, and a key the JWKS does not hold. The first
/// carries the `realm` challenge, each refused token the `invalid_token` one,
/// and none a `Cache-Control`. Alice's own token is accepted first.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_or_bent_token_is_refused_with_401_at_the_api() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    // Never handed to any process: the issuer the api does not trust.
    let foreign = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let api = Service::start(&topology, Role::Api).await;

    let canary = submit(
        &api,
        Bearer::Token(&idp.token(TestClaims::of(Persona::Alice))),
    )
    .await;
    // The report id is the api's: read back.
    let report_id = canary.3.as_ref().map(|body| body["report_id"].clone());
    assert_eq!(
        canary,
        (
            StatusCode::ACCEPTED,
            Vec::new(),
            Vec::new(),
            Some(json!({ "report_id": report_id }))
        )
    );

    let no_bearer = submit(&api, Bearer::None).await;
    assert_eq!(
        no_bearer,
        (
            StatusCode::UNAUTHORIZED,
            vec![MISSING_BEARER_CHALLENGE.to_owned()],
            Vec::new(),
            Some(unauthenticated("MISSING_BEARER"))
        )
    );

    let alice = || TestClaims::of(Persona::Alice);
    // Each case's plugin error below becomes the authn resolver's
    // `Unauthorized`, which the listener maps to `AUTHN_FAILED`.
    let bent = [
        // `TokenExpired`.
        (
            "expired",
            idp.token(alice().expires_at(SystemTime::now() - Duration::from_secs(600))),
        ),
        // `UntrustedIssuer`.
        ("foreign issuer", foreign.token(alice())),
        // `InvalidAudience`.
        (
            "another audience",
            idp.token(alice().audience("other-service")),
        ),
        // A missing `tenant_id` claim.
        ("no tenant", idp.token(alice().without_tenant())),
        // An invalid subject id.
        (
            "subject not a uuid",
            idp.token(alice().subject_text("not-a-uuid")),
        ),
        // `KidNotFound`.
        ("unknown key", idp.token(alice().unknown_key())),
    ];
    for (case, token) in bent {
        let answer = submit(&api, Bearer::Token(&token)).await;
        assert_eq!(
            (case, answer),
            (
                case,
                (
                    StatusCode::UNAUTHORIZED,
                    vec![INVALID_TOKEN_CHALLENGE.to_owned()],
                    Vec::new(),
                    Some(unauthenticated("AUTHN_FAILED"))
                )
            )
        );
    }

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

/// The page reads its sign-in settings before any user signed in, so the
/// route is served without a token: 200 with the identity provider's URL as
/// configured, the realm and the page's public client, which is no secret,
/// and no challenge. The listener validates no bearer on this route, so
/// Alice's token and one that expired 600 s ago get the same answer.
#[tokio::test(flavor = "multi_thread")]
async fn the_sign_in_settings_are_served_without_a_token() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy);
    let api = Service::start(&topology, Role::Api).await;
    let settings = (
        StatusCode::OK,
        Vec::new(),
        Vec::new(),
        Some(json!({
            "url": "https://localhost:8443",
            "realm": "expense-reports",
            "client_id": "reports-web",
        })),
    );

    assert_eq!(read_sign_in(&api, Bearer::None).await, settings);
    let alice = idp.token(TestClaims::of(Persona::Alice));
    assert_eq!(read_sign_in(&api, Bearer::Token(&alice)).await, settings);
    let expired = idp.token(
        TestClaims::of(Persona::Alice).expires_at(SystemTime::now() - Duration::from_secs(600)),
    );
    assert_eq!(read_sign_in(&api, Bearer::Token(&expired)).await, settings);

    for output in [
        api.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// The page loads before any user signed in, so its two files are served
/// without a token: `GET /` answers `index.html` and `GET /app.js` answers
/// `app.js`, each with its bytes as they are in `page_dir` and its content
/// type. The listener validates no bearer on these routes, so Alice's token
/// and one that expired 600 s ago get the same answer. An authenticated route
/// still answers 401 with no bearer.
#[tokio::test(flavor = "multi_thread")]
async fn the_page_files_are_served_without_a_token() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy);
    let page_dir =
        tempfile::tempdir().unwrap_or_else(|error| panic!("create the page directory: {error}"));
    std::fs::write(page_dir.path().join("index.html"), INDEX)
        .unwrap_or_else(|error| panic!("write index.html: {error}"));
    std::fs::write(page_dir.path().join("app.js"), APP_JS)
        .unwrap_or_else(|error| panic!("write app.js: {error}"));
    let api = Service::start_with(
        &topology,
        Role::Api,
        &Changes {
            env: vec![(PAGE_DIR_VARIABLE, page_dir.path().display().to_string())],
            unset: Vec::new(),
            line_edits: Vec::new(),
        },
    )
    .await;
    let index = (
        StatusCode::OK,
        vec!["text/html; charset=utf-8".to_owned()],
        INDEX.as_bytes().to_vec(),
    );
    let app_js = (
        StatusCode::OK,
        vec!["text/javascript; charset=utf-8".to_owned()],
        APP_JS.as_bytes().to_vec(),
    );

    let alice = idp.token(TestClaims::of(Persona::Alice));
    let expired = idp.token(
        TestClaims::of(Persona::Alice).expires_at(SystemTime::now() - Duration::from_secs(600)),
    );
    for bearer in [Bearer::None, Bearer::Token(&alice), Bearer::Token(&expired)] {
        assert_eq!(read_page_file(&api, "/", bearer).await, index);
        assert_eq!(read_page_file(&api, "/app.js", bearer).await, app_js);
    }

    let request = client()
        .get(api.url(TENANT_ACTIVITY_ROUTE))
        .header("traceparent", TRACE_PARENT);
    assert_eq!(
        send(request, Bearer::None).await,
        (
            StatusCode::UNAUTHORIZED,
            vec![MISSING_BEARER_CHALLENGE.to_owned()],
            Vec::new(),
            Some(json!({
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
                "title": "Unauthenticated",
                "status": 401,
                "detail": "Authentication required",
                "instance": TENANT_ACTIVITY_ROUTE,
                "trace_id": TRACE_ID,
                "context": { "reason": "MISSING_BEARER" },
            }))
        )
    );

    for output in [
        api.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}
