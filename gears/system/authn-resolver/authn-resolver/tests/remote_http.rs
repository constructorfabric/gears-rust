#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! Verify both operations on the production `OoP` listener against authn-resolver
//! DESIGN §3.3, including Problem types and statuses, workload `401` reasons,
//! the 64 KiB limit, `no-store` and `OpenAPI`. Report only the case on failure.

mod remote_fixture;

use std::sync::Arc;

use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{
    AuthNResolverPluginBackend, AuthenticationOutcome, AuthenticationResult, CachePolicy,
    ClientCredentialsOutcome, ClientCredentialsResult, RejectionReason, WireSecurityContext,
};
use remote_fixture::{Backend, Credentials, Directory, INTERNAL_TOKEN, Reply, Resolver};
use serde_json::{Value, json};
use toolkit_canonical_errors::CanonicalError;
use uuid::Uuid;

const AUTHENTICATE: &str = "/authn-resolver/v1/authenticate";
const EXCHANGE: &str = "/authn-resolver/v1/exchange-client-credentials";
const LIMIT: usize = 64 * 1024;
const PRESENTED: &str = "http-matrix-presented-token";
const SENTINEL: &str = "http-matrix-backend-sentinel";
const TOKEN: Credentials = Credentials::Token(INTERNAL_TOKEN);

#[toolkit_canonical_errors::resource_error(toolkit_gts::gts_id!("cf.test.authn.http_backend.v1~"))]
struct TestBackend;

fn identity(subject: Uuid) -> WireSecurityContext {
    WireSecurityContext::new(subject, Uuid::from_u128(52), Vec::new())
}

async fn serve(mock: &Arc<MockAuthNResolver>) -> Resolver {
    let directory = Arc::new(Directory::default());
    let backend = Arc::clone(mock) as Arc<dyn AuthNResolverPluginBackend>;
    remote_fixture::dedicated(Backend::Double(backend), &directory).await
}

fn body_for(path: &str) -> Value {
    if path == AUTHENTICATE {
        json!({ "bearer_token": PRESENTED })
    } else {
        json!({ "client_id": "svc", "client_secret": "secret" })
    }
}

/// A JSON body of exactly `size` bytes for `path`, padded inside a string field.
fn body_of_size(path: &str, size: usize) -> Vec<u8> {
    let (prefix, suffix) = if path == AUTHENTICATE {
        (r#"{"bearer_token":""#, r#""}"#)
    } else {
        (r#"{"client_id":"svc","client_secret":""#, r#""}"#)
    };
    let pad = size - prefix.len() - suffix.len();
    format!("{prefix}{}{suffix}", "a".repeat(pad)).into_bytes()
}

/// A case name, the path, the media type, the body and the expected status.
type Invalid = (&'static str, &'static str, &'static str, Vec<u8>, u16);

/// A case name, the backend's error and the expected status.
type Failure = (&'static str, fn() -> CanonicalError, u16);

fn no_store(reply: &Reply) -> bool {
    reply.cache_control.as_deref() == Some("no-store")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workload_credentials_are_checked_before_the_handler() {
    let mock = Arc::new(MockAuthNResolver::new());
    let resolver = serve(&mock).await;
    let cases = [
        (Credentials::None, "MISSING_INTERNAL_TOKEN"),
        (
            Credentials::Token("not-the-internal-token"),
            "INTERNAL_AUTH_FAILED",
        ),
        (Credentials::Token(" "), "INVALID_INTERNAL_TOKEN"),
        (Credentials::Bearer(PRESENTED), "MISSING_INTERNAL_TOKEN"),
        (
            Credentials::Both(INTERNAL_TOKEN, PRESENTED),
            "MIXED_CREDENTIALS",
        ),
    ];
    for path in [AUTHENTICATE, EXCHANGE] {
        for (credentials, reason) in cases {
            let reply =
                remote_fixture::post(&resolver.base_url, path, credentials, &body_for(path)).await;
            let case = credentials.name();
            assert!(reply.is_problem(401), "{path} with {case}: a 401 Problem");
            assert!(
                reply.reason() == Some(reason),
                "{path} with {case}: the expected reason"
            );
            assert!(!reply.mentions(PRESENTED), "{path} with {case}: no echo");
        }
    }
    mock.assert_authenticate_not_called();
    mock.assert_exchange_not_called();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn answers_and_rejections_are_200_no_store() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(MockAuthNResolver::rejected(RejectionReason::Invalid)));
    mock.exchange_returns(Ok(MockAuthNResolver::issued(
        identity(Uuid::from_u128(51)),
        "http-issued",
    )));
    let resolver = serve(&mock).await;

    let rejected = remote_fixture::post(
        &resolver.base_url,
        AUTHENTICATE,
        TOKEN,
        &body_for(AUTHENTICATE),
    )
    .await;
    assert!(
        rejected.status == 200 && no_store(&rejected),
        "a rejection is a 200, no-store"
    );
    assert!(
        rejected
            .body
            .as_ref()
            .and_then(|body| body.get("outcome"))
            .and_then(Value::as_str)
            == Some("rejected"),
        "authenticate: outcome rejected"
    );
    assert!(!rejected.mentions(PRESENTED), "the token is not echoed");

    let issued =
        remote_fixture::post(&resolver.base_url, EXCHANGE, TOKEN, &body_for(EXCHANGE)).await;
    assert!(
        issued.status == 200 && no_store(&issued),
        "an issuance is a 200, no-store"
    );
    assert!(
        issued
            .body
            .as_ref()
            .and_then(|body| body.get("outcome"))
            .and_then(Value::as_str)
            == Some("issued"),
        "exchange: outcome issued"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invalid_requests_are_problems_before_the_plugin() {
    let mock = Arc::new(MockAuthNResolver::new());
    let resolver = serve(&mock).await;
    let json_body = |value: Value| serde_json::to_vec(&value).unwrap();
    let cases: [Invalid; 6] = [
        (
            "an empty bearer",
            AUTHENTICATE,
            "application/json",
            json_body(json!({ "bearer_token": "" })),
            400,
        ),
        (
            "an empty client id",
            EXCHANGE,
            "application/json",
            json_body(json!({ "client_id": "", "client_secret": "x" })),
            400,
        ),
        (
            "malformed JSON",
            AUTHENTICATE,
            "application/json",
            b"{".to_vec(),
            400,
        ),
        (
            "a plain-text body",
            AUTHENTICATE,
            "text/plain",
            json_body(body_for(AUTHENTICATE)),
            415,
        ),
        (
            "a mistyped field",
            AUTHENTICATE,
            "application/json",
            json_body(json!({ "bearer_token": 5 })),
            422,
        ),
        (
            "empty scopes",
            EXCHANGE,
            "application/json",
            json_body(json!({ "client_id": "svc", "client_secret": "x", "scopes": [] })),
            422,
        ),
    ];
    for (case, path, content_type, bytes, status) in cases {
        let reply =
            remote_fixture::post_raw(&resolver.base_url, path, TOKEN, content_type, bytes).await;
        assert!(reply.is_problem(status), "{case}: a {status} Problem");
        assert!(no_store(&reply), "{case}: no-store");
        assert!(!reply.mentions(PRESENTED), "{case}: no echo");
    }
    mock.assert_authenticate_not_called();
    mock.assert_exchange_not_called();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_body_limit_is_64_kib_on_both_operations() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(MockAuthNResolver::rejected(RejectionReason::Invalid)));
    mock.exchange_returns(Ok(MockAuthNResolver::credentials_rejected(
        RejectionReason::InvalidClient,
    )));
    let resolver = serve(&mock).await;

    for path in [AUTHENTICATE, EXCHANGE] {
        let at = remote_fixture::post_raw(
            &resolver.base_url,
            path,
            TOKEN,
            "application/json",
            body_of_size(path, LIMIT),
        )
        .await;
        assert!(
            at.status == 200 && no_store(&at),
            "{path}: 64 KiB passes, no-store"
        );
        let over = remote_fixture::post_raw(
            &resolver.base_url,
            path,
            TOKEN,
            "application/json",
            body_of_size(path, LIMIT + 1),
        )
        .await;
        assert!(
            over.is_problem(413),
            "{path}: one byte more is a 413 Problem"
        );
        assert!(no_store(&over), "{path}: the 413 is no-store");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn backend_failures_are_neutral_problems_on_both_operations() {
    let cases: [Failure; 4] = [
        (
            "unimplemented",
            || TestBackend::unimplemented(SENTINEL).create(),
            501,
        ),
        (
            "unavailable",
            || {
                CanonicalError::service_unavailable()
                    .with_detail(SENTINEL)
                    .create()
            },
            503,
        ),
        (
            "deadline exceeded",
            || TestBackend::deadline_exceeded(SENTINEL).create(),
            503,
        ),
        (
            "unauthenticated",
            || {
                CanonicalError::unauthenticated()
                    .with_reason(SENTINEL)
                    .create()
            },
            500,
        ),
    ];
    for (case, error, status) in cases {
        let mock = Arc::new(MockAuthNResolver::new());
        mock.authenticate_returns(Err(error()));
        mock.exchange_returns(Err(error()));
        let resolver = serve(&mock).await;

        for path in [AUTHENTICATE, EXCHANGE] {
            let reply =
                remote_fixture::post(&resolver.base_url, path, TOKEN, &body_for(path)).await;
            assert!(
                reply.is_problem(status),
                "{path}, {case}: a {status} Problem"
            );
            assert!(no_store(&reply), "{path}, {case}: no-store");
            assert!(!reply.mentions(SENTINEL), "{path}, {case}: no backend text");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expired_plugin_successes_are_refused_before_sending_credentials() {
    let mock = Arc::new(MockAuthNResolver::new());
    let past = identity(Uuid::from_u128(51)).with_expires_at(time::UtcDateTime::UNIX_EPOCH);
    let policy = CachePolicy::MaxAge(std::time::Duration::from_secs(60));
    mock.authenticate_returns(Ok(AuthenticationOutcome::Authenticated(
        AuthenticationResult::new(past.clone(), policy).with_access_token(SENTINEL),
    )));
    mock.exchange_returns(Ok(ClientCredentialsOutcome::Issued(
        ClientCredentialsResult::new(past, policy).with_access_token(SENTINEL),
    )));
    let resolver = serve(&mock).await;

    let inbound = remote_fixture::post(
        &resolver.base_url,
        AUTHENTICATE,
        TOKEN,
        &body_for(AUTHENTICATE),
    )
    .await;
    assert!(inbound.status == 200 && no_store(&inbound));
    assert!(
        inbound.body == Some(json!({"outcome": "rejected", "reason": "expired"})),
        "authenticate should return only an expiry rejection"
    );

    let s2s = remote_fixture::post(&resolver.base_url, EXCHANGE, TOKEN, &body_for(EXCHANGE)).await;
    assert!(s2s.is_problem(503) && no_store(&s2s));
    assert!(!s2s.mentions(SENTINEL));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unusable_success_is_a_500_on_both_operations() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(AuthenticationOutcome::Authenticated(
        AuthenticationResult::new(identity(Uuid::nil()), CachePolicy::NoStore),
    )));
    mock.exchange_returns(Ok(ClientCredentialsOutcome::Issued(
        ClientCredentialsResult::new(identity(Uuid::nil()), CachePolicy::NoStore)
            .with_access_token("http-unusable"),
    )));
    let resolver = serve(&mock).await;

    for path in [AUTHENTICATE, EXCHANGE] {
        let reply = remote_fixture::post(&resolver.base_url, path, TOKEN, &body_for(path)).await;
        assert!(
            reply.is_problem(500),
            "{path}, a nil identity: a 500 Problem"
        );
        assert!(no_store(&reply), "{path}: no-store");
        assert!(!reply.mentions("http-unusable"), "{path}: no issued token");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_served_openapi_documents_the_problem_statuses() {
    let mock = Arc::new(MockAuthNResolver::new());
    let resolver = serve(&mock).await;

    let openapi = remote_fixture::get(&resolver.base_url, "/openapi.json").await;

    assert!(openapi.status == 200, "the OpenAPI document is served");
    let spec = openapi.body.expect("an OpenAPI document");
    for path in [AUTHENTICATE, EXCHANGE] {
        let responses = spec.pointer(&format!(
            "/paths/{}/post/responses",
            path.replace('/', "~1")
        ));
        for status in [
            "200", "400", "401", "413", "415", "422", "500", "501", "503",
        ] {
            assert!(
                responses
                    .and_then(|responses| responses.get(status))
                    .is_some(),
                "{path} documents {status}"
            );
        }
    }
}
