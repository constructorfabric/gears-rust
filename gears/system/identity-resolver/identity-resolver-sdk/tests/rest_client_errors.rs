//! The REST clients against servers that fail: whatever goes wrong is an error with a
//! documented category and a fixed text. It is never an empty answer or a missing
//! record.
#![cfg(all(feature = "rest-client", feature = "rest-server"))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use common::{Client, Fixed, clients, errors, listen, peer, resolving, serve, users, viewer};
use identity_resolver_sdk::testing::MockIdentityResolver;
use identity_resolver_sdk::{
    IdentityResolverApiRestClient, IdentityResolverApiRestResolvingClient,
};
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use toolkit_canonical_errors::{CanonicalError, Problem, resource_error};
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_contract::runtime::resolving::{EndpointResolver, ResolveError};
use toolkit_contract::wiring::ClientTuning;

/// Text of a peer. It must never get to a caller.
const SENTINEL: &str = "peer-sentinel-41c7";

#[resource_error(toolkit_gts::gts_id!("cf.test.identity.peer.v1~"))]
struct Peer;

/// A category that a caller of the clients can get.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Category {
    InvalidArgument,
    Unauthenticated,
    PermissionDenied,
    DeadlineExceeded,
    Unavailable(Option<u64>),
    Internal,
}

fn category(err: &CanonicalError) -> Category {
    match err {
        CanonicalError::InvalidArgument { .. } => Category::InvalidArgument,
        CanonicalError::Unauthenticated { .. } => Category::Unauthenticated,
        CanonicalError::PermissionDenied { .. } => Category::PermissionDenied,
        CanonicalError::DeadlineExceeded { .. } => Category::DeadlineExceeded,
        CanonicalError::ServiceUnavailable { .. } => {
            Category::Unavailable(err.retry_after_seconds())
        }
        CanonicalError::Internal { .. } => Category::Internal,
        other => panic!("not a category of the clients: {other:?}"),
    }
}

/// The errors of both operations of both clients on `endpoint`.
async fn all_errors(endpoint: &str, case: &str) -> Vec<(&'static str, CanonicalError)> {
    let mut all = Vec::new();
    for (name, client) in clients(endpoint) {
        let errors = errors(&client, &viewer(), case).await;
        all.extend(errors.map(|err| (name, err)));
    }
    all
}

/// Both operations of both clients on `endpoint` fail with `expected`, without text
/// of the peer.
async fn assert_errors(endpoint: &str, expected: Category, case: &str) {
    for (name, err) in all_errors(endpoint, case).await {
        assert_eq!(category(&err), expected, "{case}, {name}: {err:?}");
        let text = format!("{err:?} {err}");
        assert!(!text.contains(SENTINEL), "{case}, {name}: {text}");
    }
}

#[tokio::test]
async fn every_error_of_a_resolver_keeps_its_meaning_and_loses_its_text() {
    let unavailable = || CanonicalError::service_unavailable().with_detail(SENTINEL);
    let cases = [
        (
            Peer::invalid_argument().with_constraint(SENTINEL).create(),
            Category::InvalidArgument,
        ),
        (
            CanonicalError::unauthenticated()
                .with_reason(SENTINEL)
                .create(),
            Category::Unauthenticated,
        ),
        (
            Peer::permission_denied().with_reason(SENTINEL).create(),
            Category::PermissionDenied,
        ),
        (unavailable().create(), Category::Unavailable(None)),
        (
            unavailable().with_retry_after_seconds(7).create(),
            Category::Unavailable(Some(7)),
        ),
        (
            CanonicalError::internal(SENTINEL).create(),
            Category::Internal,
        ),
        // The contract has none of these. None of them may look like an answer.
        (
            Peer::not_found(SENTINEL).with_resource(SENTINEL).create(),
            Category::Unavailable(None),
        ),
        (
            Peer::resource_exhausted(SENTINEL)
                .with_quota_violation(SENTINEL, SENTINEL)
                .create(),
            Category::Unavailable(None),
        ),
        (
            Peer::deadline_exceeded(SENTINEL).create(),
            Category::Unavailable(None),
        ),
        (Peer::unimplemented(SENTINEL).create(), Category::Internal),
    ];
    let service = Arc::new(MockIdentityResolver::default());
    let endpoint = serve(&service).await;
    for (error, expected) in cases {
        let case = error.title().to_owned();
        service.fail_with(error);
        assert_errors(&endpoint, expected, &case).await;
    }
}

/// How a peer says that something is wrong.
#[derive(Debug, Clone, Copy)]
enum Says {
    /// A problem of the platform with this category.
    Canonical(&'static str),
    /// A problem document of anybody else.
    PlainProblem,
    /// A JSON object that is no problem document. The client cannot tell.
    AnyObject,
    /// The page of a proxy.
    Page,
    Nothing,
}

/// An error of the platform with the text of a peer.
fn canonical(category: &str) -> CanonicalError {
    match category {
        "invalid_argument" => Peer::invalid_argument().with_constraint(SENTINEL).create(),
        "unauthenticated" => CanonicalError::unauthenticated()
            .with_reason(SENTINEL)
            .create(),
        "permission_denied" => Peer::permission_denied().with_reason(SENTINEL).create(),
        "not_found" => Peer::not_found(SENTINEL).with_resource(SENTINEL).create(),
        "already_exists" => Peer::already_exists(SENTINEL)
            .with_resource(SENTINEL)
            .create(),
        "resource_exhausted" => Peer::resource_exhausted(SENTINEL)
            .with_quota_violation(SENTINEL, SENTINEL)
            .create(),
        "deadline_exceeded" => Peer::deadline_exceeded(SENTINEL).create(),
        "unimplemented" => Peer::unimplemented(SENTINEL).create(),
        "service_unavailable" => CanonicalError::service_unavailable()
            .with_detail(SENTINEL)
            .create(),
        "internal" => CanonicalError::internal(SENTINEL).create(),
        other => panic!("no sample for {other}"),
    }
}

/// A peer that answers `status` and says it like `says`, with or without a hint when to
/// retry.
async fn says(status: u16, says: Says, hint: bool) -> String {
    let (content_type, body) = match says {
        Says::Canonical(category) => {
            let mut problem = Problem::from_error(&canonical(category)).unwrap();
            problem.status = Some(status);
            CanonicalError::try_from(problem.clone()).expect("a problem of the platform");
            let body = serde_json::to_string(&problem).unwrap();
            ("application/problem+json", body)
        }
        Says::PlainProblem => (
            "application/problem+json",
            json!({ "type": "about:blank", "title": SENTINEL, "status": status }).to_string(),
        ),
        Says::AnyObject => (
            "application/json",
            json!({ "message": SENTINEL }).to_string(),
        ),
        Says::Page => ("text/html", format!("<html>{SENTINEL}</html>")),
        Says::Nothing => ("text/plain", String::new()),
    };
    let app = axum::Router::new().fallback(move || async move {
        let status = axum::http::StatusCode::from_u16(status).unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("content-type", content_type.parse().unwrap());
        if hint {
            headers.insert("retry-after", "9".parse().unwrap());
        }
        (status, headers, body)
    });
    listen(app).await
}

/// Each row of the table of errors in DESIGN 3.3: for a problem of the platform, for a
/// problem of a gateway, and for no problem at all.
#[tokio::test]
async fn every_status_has_the_documented_category_whatever_the_body_says() {
    use Category::{Internal, InvalidArgument, PermissionDenied, Unauthenticated};
    let unavailable = Category::Unavailable(None);
    for (status, category, problem, no_problem) in [
        // A problem of the platform never has a redirect as its status.
        (301, "", unavailable, unavailable),
        (308, "", unavailable, unavailable),
        (400, "invalid_argument", InvalidArgument, Internal),
        (401, "unauthenticated", Unauthenticated, Unauthenticated),
        (403, "permission_denied", PermissionDenied, PermissionDenied),
        (404, "not_found", unavailable, unavailable),
        (405, "not_found", unavailable, unavailable),
        (413, "invalid_argument", InvalidArgument, Internal),
        (415, "invalid_argument", InvalidArgument, Internal),
        (422, "invalid_argument", InvalidArgument, Internal),
        (429, "resource_exhausted", unavailable, unavailable),
        (500, "internal", Internal, Internal),
        (502, "service_unavailable", unavailable, unavailable),
        (503, "service_unavailable", unavailable, unavailable),
        (504, "deadline_exceeded", unavailable, unavailable),
        // Anything else.
        (409, "already_exists", Internal, Internal),
        (501, "unimplemented", Internal, Internal),
    ] {
        if !category.is_empty() {
            let endpoint = says(status, Says::Canonical(category), false).await;
            assert_errors(&endpoint, problem, &format!("{status}, {category}")).await;
        }
        for (body, expected) in [
            (Says::PlainProblem, problem),
            (Says::AnyObject, problem),
            (Says::Page, no_problem),
            (Says::Nothing, no_problem),
        ] {
            let endpoint = says(status, body, false).await;
            assert_errors(&endpoint, expected, &format!("{status}, {body:?}")).await;
        }
    }
}

/// A problem of the platform names its category itself. A gear can give it another status
/// of the same class.
#[tokio::test]
async fn a_problem_of_the_platform_keeps_its_category_with_another_status() {
    for (status, category, expected) in [
        (409, "invalid_argument", Category::InvalidArgument),
        (400, "permission_denied", Category::PermissionDenied),
        (400, "resource_exhausted", Category::Unavailable(None)),
        (500, "service_unavailable", Category::Unavailable(None)),
    ] {
        let endpoint = says(status, Says::Canonical(category), false).await;
        assert_errors(&endpoint, expected, &format!("{status}, {category}")).await;
    }
}

/// The status in a problem of the platform is the one that counts, also when a proxy has
/// given the response another one. A plain problem that contradicts its response counts as
/// a page, and so does one that cannot be read.
#[tokio::test]
async fn a_problem_can_contradict_its_response() {
    let unavailable = Category::Unavailable(None);
    let of_the_platform = |category, status| {
        let mut problem = Problem::from_error(&canonical(category)).unwrap();
        problem.status = Some(status);
        CanonicalError::try_from(problem.clone()).expect("a problem of the platform");
        serde_json::to_value(problem).unwrap()
    };
    let plain = |status: u16| json!({ "type": "about:blank", "title": SENTINEL, "status": status });
    let mut cases = vec![
        (400, of_the_platform("not_found", 404), unavailable),
        (500, of_the_platform("deadline_exceeded", 504), unavailable),
        (400, plain(500), Category::Internal),
        (400, plain(422), Category::Internal),
        (500, plain(400), Category::Internal),
        (404, plain(400), unavailable),
        (401, plain(400), Category::Unauthenticated),
        (400, json!({ "status": "400" }), Category::Internal),
        (400, json!({ "detail": [SENTINEL] }), Category::Internal),
        (400, json!([SENTINEL]), Category::Internal),
    ];
    for status in [404, 405, 502, 504] {
        let refused = of_the_platform("invalid_argument", 400);
        cases.push((status, refused, Category::InvalidArgument));
        let denied = of_the_platform("permission_denied", 403);
        cases.push((status, denied, Category::PermissionDenied));
    }
    for (status, body, expected) in cases {
        let headers = &[("content-type", "application/problem+json")];
        let (endpoint, _) = peer(status, headers, body.to_string()).await;
        assert_errors(&endpoint, expected, &format!("{status}, {body}")).await;
    }
}

#[tokio::test]
async fn the_retry_hint_of_a_gateway_is_kept() {
    for (status, category) in [
        (429, "resource_exhausted"),
        (502, "service_unavailable"),
        (503, "service_unavailable"),
        (504, "deadline_exceeded"),
    ] {
        for body in [
            Says::Canonical(category),
            Says::PlainProblem,
            Says::Page,
            Says::Nothing,
        ] {
            let endpoint = says(status, body, true).await;
            let case = format!("{status}, {body:?}");
            assert_errors(&endpoint, Category::Unavailable(Some(9)), &case).await;
        }
    }
}

/// An older resolver, or a server that is no resolver: the routes are not there.
/// The first server answers with a bare `404`, the second with the `404` problem
/// of the platform.
#[tokio::test]
async fn a_missing_route_is_not_an_empty_answer() {
    let bare = listen(axum::Router::new()).await;
    let problem = json!({
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~",
        "title": "Not Found",
        "status": 404,
        "detail": SENTINEL,
        "context": { "resource_type": SENTINEL, "resource_name": SENTINEL },
    });
    let headers = &[("content-type", "application/problem+json")];
    let (with_problem, _) = peer(404, headers, problem.to_string()).await;

    for endpoint in [bare, with_problem] {
        assert_errors(&endpoint, Category::Unavailable(None), "no route").await;
    }
}

/// A `200` that is not an answer of the contract.
#[tokio::test]
async fn an_unreadable_success_is_not_an_empty_answer() {
    let page = format!("<html>{SENTINEL}</html>");
    for body in [
        "",
        "{}",
        "null",
        "[]",
        "[[]]",
        "[false]",
        r#"{"ids":[]}"#,
        r#"{"users":null,"in_tenant":null}"#,
        page.as_str(),
    ] {
        let (endpoint, _) = peer(200, &[("content-type", "application/json")], body).await;
        assert_errors(&endpoint, Category::Internal, &format!("body {body:?}")).await;
    }
    let (no_content, _) = peer(204, &[], "").await;
    assert_errors(&no_content, Category::Internal, "204").await;
}

/// A part of an answer, or one that somebody on the way has changed, is no answer. The
/// body looks like "no records" and "not in the tenant".
#[tokio::test]
async fn only_a_200_is_an_answer() {
    let nothing = r#"{"users":[],"in_tenant":false}"#;
    for status in [201, 202, 203, 206, 207, 226] {
        let headers = &[("content-type", "application/json"), ("retry-after", "9")];
        let (endpoint, calls) = peer(status, headers, nothing).await;
        assert_errors(&endpoint, Category::Internal, &format!("status {status}")).await;
        assert_eq!(calls.load(Ordering::SeqCst), 4, "each call is sent once");
    }
}

/// The transport stops reading at its limit of 10 MB. No answer of the contract is so
/// large, and this is no answer either.
#[tokio::test]
async fn an_answer_above_the_limit_of_the_transport_is_unavailable() {
    let user = json!({ "id": common::USER, "tenant_id": common::TENANT });
    let body = json!({ "users": vec![user; 120_000], "in_tenant": true }).to_string();
    assert!(body.len() > 10 * 1024 * 1024);
    let (endpoint, _) = peer(200, &[("content-type", "application/json")], body).await;
    assert_errors(&endpoint, Category::Unavailable(None), "a huge body").await;
}

/// A resolver never redirects, so something else answers at this address. The clients do
/// not go where it points: the credential and the ids would go there too.
#[tokio::test]
async fn a_redirect_is_not_followed() {
    let everything = r#"{"users":[],"in_tenant":false}"#;
    for status in [301, 302, 303, 307, 308] {
        let elsewhere = Arc::new(AtomicUsize::new(0));
        let asked = Arc::clone(&elsewhere);
        let app = axum::Router::new()
            .route(
                "/elsewhere",
                axum::routing::any(move || {
                    asked.fetch_add(1, Ordering::SeqCst);
                    async move { ([("content-type", "application/json")], everything) }
                }),
            )
            .fallback(move || async move {
                let status = axum::http::StatusCode::from_u16(status).unwrap();
                (status, [("location", "/elsewhere")])
            });
        let endpoint = listen(app).await;

        let case = format!("redirect {status}");
        assert_errors(&endpoint, Category::Unavailable(None), &case).await;

        assert_eq!(elsewhere.load(Ordering::SeqCst), 0, "{case}");
    }
}

/// The clients never repeat a call. A caller that wants another attempt makes one.
#[tokio::test]
async fn a_failed_call_is_not_repeated() {
    let (endpoint, asked) = peer(503, &[("retry-after", "0")], "").await;
    let errors = all_errors(&endpoint, "503").await;
    assert_eq!(errors.len(), 4, "two clients with two calls");
    assert_eq!(asked.load(Ordering::SeqCst), errors.len());
    // A hint of zero seconds is one second for the caller.
    for (name, err) in errors {
        assert_eq!(category(&err), Category::Unavailable(Some(1)), "{name}");
    }
}

#[tokio::test]
async fn nobody_at_the_address_is_unavailable() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    assert_errors(&endpoint, Category::Unavailable(None), "nobody listens").await;
}

/// How far a server gets before it stops.
#[derive(Debug, Clone, Copy)]
enum StopsAfter {
    TheRequest,
    HalfOfTheBody,
}

/// The server has the request and is silent. The deadline of the client ends the
/// call: the clock moves only when there is nothing else to do.
#[tokio::test]
async fn a_slow_server_ends_at_the_deadline() {
    for stops_after in [StopsAfter::TheRequest, StopsAfter::HalfOfTheBody] {
        for (name, call, listener) in slow_calls().await {
            let call = tokio::spawn(call);
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 4096];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            if matches!(stops_after, StopsAfter::HalfOfTheBody) {
                let half = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                            content-length: 100\r\n\r\n{\"users\":[";
                socket.write_all(half.as_bytes()).await.unwrap();
                socket.flush().await.unwrap();
            }

            tokio::time::pause();
            let started = tokio::time::Instant::now();
            let err = call.await.unwrap().expect_err(name);
            let waited = started.elapsed();
            tokio::time::resume();

            let case = format!("{stops_after:?}, {name}: {err:?}");
            assert_eq!(category(&err), Category::DeadlineExceeded, "{case}");
            assert!(waited <= DEADLINE + Duration::from_secs(1), "{case}");
            // It waited, and did not give this category at once.
            assert!(waited >= DEADLINE / 2, "{case}");
        }
    }
}

/// A call that is not sent is an error like any other.
#[tokio::test]
async fn an_open_breaker_and_a_full_client_are_unavailable() {
    // The breaker is on by default. It opens at the tenth failed call.
    let (endpoint, calls) = peer(502, &[], "").await;
    let client = resolving(Arc::new(Fixed(endpoint)), None);
    for _ in 0..12 {
        let err = client.get_users(viewer(), users()).await;
        let err = err.expect_err("a failed call");
        assert!(
            matches!(category(&err), Category::Unavailable(_)),
            "{err:?}"
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 10);
    // The server is there, so a success that is no answer does not open it.
    let (endpoint, calls) = peer(206, &[], "").await;
    let client = resolving(Arc::new(Fixed(endpoint)), None);
    for _ in 0..12 {
        let err = client.get_users(viewer(), users()).await;
        assert_eq!(category(&err.expect_err("no answer")), Category::Internal);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 12);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let config = ClientConfig::new(endpoint.as_str())
        .with_require_tls(false)
        .with_max_concurrent_requests(Some(1));
    let client: Client = Arc::new(IdentityResolverApiRestClient::new(config).unwrap());
    let first = Arc::clone(&client);
    let first = tokio::spawn(async move { first.get_users(viewer(), users()).await });
    let _connection = listener.accept().await.unwrap();

    let second = client.get_users(viewer(), users()).await;

    let err = second.expect_err("one call at a time");
    assert!(
        matches!(category(&err), Category::Unavailable(_)),
        "{err:?}"
    );
    first.abort();
}

const DEADLINE: Duration = Duration::from_secs(20);

type Call = std::pin::Pin<Box<dyn Future<Output = Result<(), CanonicalError>> + Send>>;

/// One call of each client with [`DEADLINE`], each with a listener of its own.
async fn slow_calls() -> Vec<(&'static str, Call, tokio::net::TcpListener)> {
    let call = |client: Client| -> Call {
        Box::pin(async move { client.get_users(viewer(), users()).await.map(drop) })
    };
    let mut all = Vec::new();
    for name in ["fixed", "resolving"] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let config = ClientConfig::new(endpoint.as_str())
            .with_require_tls(false)
            .with_timeout(DEADLINE);
        let directory = Arc::new(Fixed(endpoint));
        let client: Client = match name {
            "fixed" => Arc::new(IdentityResolverApiRestClient::new(config).unwrap()),
            _ => resolving(directory, Some(DEADLINE)),
        };
        all.push((name, call(client), listener));
    }
    all
}

/// A service directory that does not name an endpoint.
#[derive(Debug, Clone, Copy)]
enum NoEndpoint {
    KnowsNone,
    Fails,
    IsSilent,
}

#[async_trait]
impl EndpointResolver for NoEndpoint {
    async fn resolve_endpoint(&self, _gear: &str) -> Result<Option<String>, ResolveError> {
        match self {
            Self::KnowsNone => Ok(None),
            Self::Fails => Err(ResolveError::new(common::GEAR, SENTINEL)),
            Self::IsSilent => std::future::pending().await,
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_service_directory_without_a_resolver_is_unavailable() {
    for directory in [
        NoEndpoint::KnowsNone,
        NoEndpoint::Fails,
        NoEndpoint::IsSilent,
    ] {
        let client = resolving(Arc::new(directory), None);
        let case = format!("{directory:?}");
        for err in errors(&client, &viewer(), &case).await {
            assert_eq!(category(&err), Category::Unavailable(None), "{case}");
            assert!(!format!("{err:?}").contains(SENTINEL), "{case}: {err:?}");
        }
    }
}

/// The answers say who is who, and a credential is in each request: nothing goes out in
/// plain text unless a deployment says so.
#[tokio::test]
async fn https_is_required_unless_it_is_switched_off() {
    let service = Arc::new(MockIdentityResolver::default());
    let endpoint = serve(&service).await;

    let refused = IdentityResolverApiRestClient::new(ClientConfig::new(endpoint.as_str()));
    assert!(matches!(
        refused.map(drop),
        Err(toolkit_http::HttpError::InvalidScheme { .. })
    ));
    let resolving: Client = Arc::new(IdentityResolverApiRestResolvingClient::new(
        Arc::new(Fixed(endpoint)),
        common::GEAR,
        ClientTuning::default(),
    ));
    for err in errors(&resolving, &viewer(), "plain text").await {
        assert_eq!(category(&err), Category::Unavailable(None));
    }

    assert_eq!(service.call_count(), 0);
    let secure = ClientConfig::new("https://resolver.test");
    assert!(IdentityResolverApiRestClient::new(secure).is_ok());
}
