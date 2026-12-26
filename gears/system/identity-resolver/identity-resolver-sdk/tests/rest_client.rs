//! The REST clients of both contracts against real servers: every answer arrives,
//! and whatever goes wrong is an error. It is never an empty set, an absent group or a
//! missing record.
#![cfg(all(feature = "rest-client", feature = "rest-server"))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use common::{
    Client, Directory, Fixed, GROUP, TENANT, TOKEN, USER, both, clients, clients_with,
    clients_with_provider, ctx, direct, directories, directory_errors, directory_resolving, errors,
    group_state, listen, peer, resolver, resolving, viewer,
};
use identity_resolver_sdk::testing::{MockIdentityDirectory, MockIdentityResolver, TestGroup};
use identity_resolver_sdk::{
    GetDirectGroupIdsRequest, GetDirectGroupIdsResponse, GetGroupStateRequest,
    GetGroupStateResponse, IdentityDirectoryApiRestClient, IdentityDirectoryApiRestResolvingClient,
    IdentityResolverApiRestClient, IdentityResolverApiRestResolvingClient, MAX_DIRECT_GROUPS,
    TenantId, UserGroupId, UserGroupState, UserRef,
};
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use toolkit_canonical_errors::{CanonicalError, Problem, resource_error};
use toolkit_contract::runtime::config::{ClientConfig, CredentialState, InternalTokenProvider};
use toolkit_contract::runtime::resolving::{EndpointResolver, ResolveError};
use toolkit_contract::wiring::ClientTuning;
use uuid::Uuid;

/// Text of a peer. It must never get to a caller.
const SENTINEL: &str = "peer-sentinel-41c7";

#[resource_error(toolkit_gts::gts_id!("cf.test.identity.peer.v1~"))]
struct Peer;

fn ids(count: usize) -> Vec<UserGroupId> {
    let numbers = (0..count).map(|n| u128::try_from(n).unwrap());
    numbers
        .map(|n| UserGroupId(Uuid::from_u128(u128::MAX - n)))
        .collect()
}

#[tokio::test]
async fn both_clients_carry_both_operations() {
    let group = TestGroup::new(TENANT, GROUP, [USER]).role_assignable();
    let service = Arc::new(MockIdentityResolver::new([group.clone()]));
    let endpoint = resolver(&service).await;

    for (name, client) in clients(&endpoint) {
        let groups = client.get_direct_group_ids(ctx(), direct()).await;
        assert_eq!(groups.expect(name).group_ids, [GROUP], "{name}");
        let state = client.get_group_state(ctx(), group_state()).await;
        let active = GetGroupStateResponse::new(UserGroupState::Active, true);
        assert_eq!(state.expect(name), active, "{name}");
    }
    service.set_groups([group.deleting()]);
    for (name, client) in clients(&endpoint) {
        let state = client.get_group_state(ctx(), group_state()).await;
        let deleting = GetGroupStateResponse::new(UserGroupState::Deleting, true);
        assert_eq!(state.expect(name), deleting, "{name}");
    }
    service.set_groups([]);
    for (name, client) in clients(&endpoint) {
        let groups = client.get_direct_group_ids(ctx(), direct()).await;
        assert!(groups.expect(name).group_ids.is_empty(), "{name}");
        let state = client.get_group_state(ctx(), group_state()).await;
        let absent = GetGroupStateResponse::new(UserGroupState::Absent, false);
        assert_eq!(state.expect(name), absent, "{name}");
    }

    assert_eq!(service.direct_group_calls(), vec![direct(); 4]);
    assert_eq!(service.group_state_calls(), vec![group_state(); 6]);
}

/// About 390 KB of JSON: a limit of the client on the size of a response must
/// not make a set of the allowed size impossible.
#[tokio::test]
async fn both_clients_accept_the_largest_answer() {
    let service = Arc::new(MockIdentityResolver::default());
    let largest = GetDirectGroupIdsResponse::new(ids(MAX_DIRECT_GROUPS));
    assert!(serde_json::to_vec(&largest).unwrap().len() > 380_000);
    service.direct_groups_returns(Ok(largest.clone()));
    let endpoint = resolver(&service).await;

    for (name, client) in clients(&endpoint) {
        let groups = client.get_direct_group_ids(ctx(), direct()).await;
        assert_eq!(groups.expect(name), largest, "{name}");
    }
}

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

/// The errors of all operations of all clients of both contracts on `endpoint`.
async fn all_errors(endpoint: &str, case: &str) -> Vec<(&'static str, CanonicalError)> {
    let mut all = Vec::new();
    for (name, client) in clients(endpoint) {
        all.extend(errors(&client, case).await.map(|err| (name, err)));
    }
    for (name, client) in directories(endpoint) {
        let errors = directory_errors(&client, &viewer(), case).await;
        all.extend(errors.map(|err| (name, err)));
    }
    all
}

/// All operations of both contracts on `endpoint` fail with `expected`, without text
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
    let directory = Arc::new(MockIdentityDirectory::default());
    let endpoint = both(&service, &directory).await;
    for (error, expected) in cases {
        let case = error.title().to_owned();
        directory.fail_with(error.clone());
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
        r#"["absent",false]"#,
        r#"{"state":"absent"}"#,
        r#"{"ids":[]}"#,
        r#"{"users":null,"groups":null,"in_tenant":null}"#,
        page.as_str(),
    ] {
        let (endpoint, _) = peer(200, &[("content-type", "application/json")], body).await;
        assert_errors(&endpoint, Category::Internal, &format!("body {body:?}")).await;
    }
    let (no_content, _) = peer(204, &[], "").await;
    assert_errors(&no_content, Category::Internal, "204").await;
}

/// A part of an answer, or one that somebody on the way has changed, is no answer. The
/// body looks like "no groups", "no such group", "no records" and "not in the tenant".
#[tokio::test]
async fn only_a_200_is_an_answer() {
    let nothing = r#"{"group_ids":[],"state":"absent","role_assignable":false,"users":[],
        "groups":[],"in_tenant":false}"#;
    for status in [201, 202, 203, 206, 207, 226] {
        let headers = &[("content-type", "application/json"), ("retry-after", "9")];
        let (endpoint, calls) = peer(status, headers, nothing).await;
        assert_errors(&endpoint, Category::Internal, &format!("status {status}")).await;
        assert_eq!(calls.load(Ordering::SeqCst), 10, "each call is sent once");
    }
}

/// The transport stops reading at its limit of 10 MB. No answer of the contract is so
/// large, and this is no answer either.
#[tokio::test]
async fn an_answer_above_the_limit_of_the_transport_is_unavailable() {
    let groups = vec![GROUP; 300_000];
    let body = json!({ "group_ids": groups }).to_string();
    assert!(body.len() > 10 * 1024 * 1024);
    let (endpoint, _) = peer(200, &[("content-type", "application/json")], body).await;
    assert_errors(&endpoint, Category::Unavailable(None), "a huge body").await;
}

/// The contract promises a set within the maximum, without repeats and without a nil id,
/// also when the resolver at the other end does not keep it.
#[tokio::test]
async fn a_set_that_breaks_the_contract_is_refused() {
    let too_many = ids(MAX_DIRECT_GROUPS + 1);
    let nil = UserGroupId(Uuid::nil());
    for group_ids in [too_many, vec![GROUP, GROUP], vec![nil], vec![GROUP, nil]] {
        let body = json!({ "group_ids": group_ids }).to_string();
        let (endpoint, _) = peer(200, &[("content-type", "application/json")], body).await;
        for (name, client) in clients(&endpoint) {
            let err = client
                .get_direct_group_ids(ctx(), direct())
                .await
                .expect_err(name);
            assert_eq!(category(&err), Category::Internal, "{name}");
        }
    }
}

#[tokio::test]
async fn a_wrong_token_is_unauthenticated_and_does_not_reach_the_resolver() {
    let service = Arc::new(MockIdentityResolver::default());
    let endpoint = resolver(&service).await;

    for (name, client) in clients_with(&endpoint, "another-token") {
        for err in errors(&client, name).await {
            assert_eq!(category(&err), Category::Unauthenticated, "{name}");
        }
    }

    assert_eq!(service.call_count(), 0);
    assert_ne!(TOKEN, "another-token");
}

/// A request without a credential would show the ids to whoever is at the address, and the
/// resolver never answers it.
#[tokio::test]
async fn without_a_workload_credential_nothing_is_sent() {
    let state = |state: fn() -> CredentialState| Some(InternalTokenProvider::new(state));
    let missing = "IDENTITY_RESOLVER_NO_WORKLOAD_CREDENTIAL";
    let (endpoint, calls) = peer(200, &[("content-type", "application/json")], "{}").await;
    for (case, provider, expected) in [
        ("no provider", None, Category::Unauthenticated),
        (
            "not configured",
            state(|| CredentialState::NotConfigured),
            Category::Unauthenticated,
        ),
        (
            "not available now",
            state(|| CredentialState::Unavailable(SENTINEL.into())),
            Category::Unavailable(None),
        ),
        (
            "an empty token",
            state(|| CredentialState::Available(String::new().into())),
            Category::Unavailable(None),
        ),
        (
            "no valid header",
            state(|| CredentialState::Available("a\nb".to_owned().into())),
            Category::Internal,
        ),
    ] {
        for (name, client) in clients_with_provider(&endpoint, provider) {
            for err in errors(&client, case).await {
                let text = format!("{err:?}");
                assert_eq!(category(&err), expected, "{case}, {name}: {text}");
                assert!(!text.contains(SENTINEL), "{case}, {name}: {text}");
                let names_it = expected == Category::Unauthenticated;
                assert_eq!(text.contains(missing), names_it, "{case}, {name}: {text}");
            }
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

/// A token that is there again is used by the next call.
#[tokio::test]
async fn the_credential_is_read_for_each_call() {
    let service = Arc::new(MockIdentityResolver::default());
    let endpoint = resolver(&service).await;
    let ready = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&ready);
    let provider = InternalTokenProvider::new(move || match seen.load(Ordering::SeqCst) {
        0 => CredentialState::Unavailable("not read yet".into()),
        _ => CredentialState::Available(TOKEN.to_owned().into()),
    });
    let clients = clients_with_provider(&endpoint, Some(provider));
    for (name, client) in &clients {
        errors(client, name).await;
    }
    assert_eq!(service.call_count(), 0);
    ready.store(1, Ordering::SeqCst);
    for (name, client) in &clients {
        let answer = client.get_direct_group_ids(ctx(), direct()).await;
        answer.expect(name);
    }
    assert_eq!(service.call_count(), 2);
}

/// A newer resolver can have a state that this client does not know, and a broken one can
/// contradict itself. Neither is an answer.
#[tokio::test]
async fn a_state_that_cannot_be_read_or_true_is_an_error() {
    for body in [
        json!({ "state": "archived", "role_assignable": false }),
        json!({ "state": "archived", "role_assignable": true }),
        json!({ "state": "absent", "role_assignable": true }),
        json!({ "state": { "absent": null }, "role_assignable": false }),
    ] {
        let body = body.to_string();
        let (endpoint, _) = peer(200, &[("content-type", "application/json")], &*body).await;
        for (name, client) in clients(&endpoint) {
            let answer = client.get_group_state(ctx(), group_state()).await;
            let err = answer.expect_err(name);
            assert_eq!(category(&err), Category::Internal, "{body}, {name}");
        }
    }
}

/// A resolver never redirects, so something else answers at this address. The clients do
/// not go where it points: the credential and the ids would go there too.
#[tokio::test]
async fn a_redirect_is_not_followed() {
    let everything = r#"{"group_ids":[],"state":"absent","role_assignable":false,"users":[],
        "groups":[],"in_tenant":false}"#;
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
    let calls = all_errors(&endpoint, "503").await.len();
    assert_eq!(calls, 10, "two clients with two calls, two with three");
    assert_eq!(asked.load(Ordering::SeqCst), calls);
}

#[tokio::test]
async fn a_request_with_a_nil_id_is_refused_without_a_call() {
    let service = Arc::new(MockIdentityResolver::default());
    let endpoint = resolver(&service).await;
    let nobody = UserRef::new(TenantId(Uuid::nil()), USER);

    for (name, client) in clients(&endpoint) {
        let groups = client
            .get_direct_group_ids(ctx(), GetDirectGroupIdsRequest::new(nobody))
            .await
            .expect_err(name);
        let no_group = GetGroupStateRequest::new(TENANT, UserGroupId(Uuid::nil()));
        let state = client
            .get_group_state(ctx(), no_group)
            .await
            .expect_err(name);
        assert_eq!(category(&groups), Category::InvalidArgument, "{name}");
        assert_eq!(category(&state), Category::InvalidArgument, "{name}");
    }
    assert_eq!(service.call_count(), 0);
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
                            content-length: 100\r\n\r\n{\"group_ids\":[],\"users\":[]";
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
        let err = client.get_direct_group_ids(ctx(), direct()).await;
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
        let err = client.get_direct_group_ids(ctx(), direct()).await;
        assert_eq!(category(&err.expect_err("no answer")), Category::Internal);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 12);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let config = ClientConfig::new(endpoint.as_str())
        .with_require_tls(false)
        .with_max_concurrent_requests(Some(1));
    let config = config.with_internal_token_provider(Some(common::provider(TOKEN)));
    let client: Client = Arc::new(IdentityResolverApiRestClient::new(config).unwrap());
    let first = Arc::clone(&client);
    let first = tokio::spawn(async move { first.get_direct_group_ids(ctx(), direct()).await });
    let _connection = listener.accept().await.unwrap();

    let second = client.get_direct_group_ids(ctx(), direct()).await;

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
    let of_groups = |client: Client| -> Call {
        Box::pin(async move { client.get_direct_group_ids(ctx(), direct()).await.map(drop) })
    };
    let of_directory = |client: Directory| -> Call {
        Box::pin(async move { client.get_users(viewer(), common::users()).await.map(drop) })
    };
    let mut all = Vec::new();
    for name in [
        "fixed",
        "resolving",
        "directory, fixed",
        "directory, resolving",
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let config = ClientConfig::new(endpoint.as_str())
            .with_require_tls(false)
            .with_internal_token_provider(Some(common::provider(TOKEN)))
            .with_timeout(DEADLINE);
        let directory = Arc::new(Fixed(endpoint));
        let call = match name {
            "fixed" => of_groups(Arc::new(
                IdentityResolverApiRestClient::new(config).unwrap(),
            )),
            "resolving" => of_groups(resolving(directory, Some(DEADLINE))),
            "directory, fixed" => of_directory(Arc::new(
                IdentityDirectoryApiRestClient::new(config).unwrap(),
            )),
            _ => of_directory(directory_resolving(directory, Some(DEADLINE))),
        };
        all.push((name, call, listener));
    }
    all
}

/// A directory that does not name an endpoint.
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
async fn a_directory_without_a_resolver_is_unavailable() {
    for directory in [
        NoEndpoint::KnowsNone,
        NoEndpoint::Fails,
        NoEndpoint::IsSilent,
    ] {
        let client = resolving(Arc::new(directory), None);
        let of_viewers = directory_resolving(Arc::new(directory), None);
        let case = format!("{directory:?}");
        let of_directory = directory_errors(&of_viewers, &viewer(), &case).await;
        for err in errors(&client, &case).await.into_iter().chain(of_directory) {
            assert_eq!(category(&err), Category::Unavailable(None), "{case}");
            assert!(!format!("{err:?}").contains(SENTINEL), "{case}: {err:?}");
        }
    }
}

/// The answers say who is in which group and who is who, and a credential is in each
/// request: nothing goes out in plain text unless a deployment says so.
#[tokio::test]
async fn https_is_required_unless_it_is_switched_off() {
    let service = Arc::new(MockIdentityResolver::default());
    let directory = Arc::new(MockIdentityDirectory::default());
    let endpoint = both(&service, &directory).await;

    let plain = || ClientConfig::new(endpoint.as_str());
    for refused in [
        IdentityResolverApiRestClient::new(plain()).map(drop),
        IdentityDirectoryApiRestClient::new(plain()).map(drop),
    ] {
        assert!(matches!(
            refused,
            Err(toolkit_http::HttpError::InvalidScheme { .. })
        ));
    }
    let of_viewers: Directory = Arc::new(IdentityDirectoryApiRestResolvingClient::new(
        Arc::new(Fixed(endpoint.clone())),
        common::GEAR,
        ClientTuning::default(),
    ));
    for err in directory_errors(&of_viewers, &viewer(), "plain text").await {
        assert_eq!(category(&err), Category::Unavailable(None));
    }
    let resolving: Client = Arc::new(IdentityResolverApiRestResolvingClient::new(
        Arc::new(Fixed(endpoint)),
        common::GEAR,
        ClientTuning::default(),
    ));
    for err in errors(&resolving, "plain text").await {
        assert_eq!(category(&err), Category::Unavailable(None));
    }

    assert_eq!(service.call_count() + directory.call_count(), 0);
    let secure = || ClientConfig::new("https://resolver.test");
    assert!(IdentityResolverApiRestClient::new(secure()).is_ok());
    assert!(IdentityDirectoryApiRestClient::new(secure()).is_ok());
}

/// The answer type of the other operation is no answer either.
#[tokio::test]
async fn a_mixed_up_answer_is_an_error() {
    let absent = GetGroupStateResponse::new(UserGroupState::Absent, false);
    let body = serde_json::to_string(&absent).unwrap();
    let (endpoint, _) = peer(200, &[("content-type", "application/json")], body).await;
    for (name, client) in clients(&endpoint) {
        let err = client
            .get_direct_group_ids(ctx(), direct())
            .await
            .expect_err(name);
        assert_eq!(category(&err), Category::Internal, "{name}");
    }
}
