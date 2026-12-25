//! The HTTP Basic auth plugin through the whole gateway: upstream writes,
//! the header the upstream receives, failures at request time and what
//! errors and logs show (scenarios 9.3 and 9.7).

use std::collections::HashMap;
use std::sync::Arc;

use http::{Method, StatusCode};
use oagw_sdk::{
    AuthConfig, Body, CreateRouteRequest, CreateUpstreamRequest, Endpoint, HTTP_PROTOCOL_ID,
    HeadersConfig, HttpMatch, HttpMethod, MatchRules, PassthroughMode, PathSuffixMode,
    RequestHeaderRules, Scheme, Server, SharingMode, UpdateUpstreamRequest,
};
use serde_json::json;
use toolkit_canonical_errors::CanonicalError;

use crate::domain::gts_helpers::BASIC_AUTH_PLUGIN_ID;
use crate::infra::plugin::log_capture::Logs;
use crate::infra::proxy::credstore_spy::{CredStoreSpy, SpySecret};
use crate::test_support::{AppHarness, MockBody, MockGuard, MockResponse};

const API: &str = "/api/resource";
const USER_REF: &str = "legacy-user-ref";
const PASS_REF: &str = "legacy-pass-ref";

fn store(username: &str, password: &str) -> Arc<CredStoreSpy> {
    Arc::new(CredStoreSpy::with_entries(vec![
        SpySecret::new(USER_REF, username),
        SpySecret::new(PASS_REF, password),
    ]))
}

async fn harness(store: &Arc<CredStoreSpy>) -> AppHarness {
    AppHarness::builder()
        .with_credstore(store.clone())
        .build()
        .await
}

fn mock_api() -> MockGuard {
    let mut guard = MockGuard::new();
    guard.mock(
        "GET",
        API,
        MockResponse {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: MockBody::Json(json!({"ok": true})),
        },
    );
    guard
}

fn basic(entries: &[(&str, &str)]) -> AuthConfig {
    AuthConfig {
        plugin_type: BASIC_AUTH_PLUGIN_ID.into(),
        sharing: SharingMode::Private,
        config: Some(
            entries
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<HashMap<_, _>>(),
        ),
    }
}

fn valid_auth() -> AuthConfig {
    basic(&[
        ("username_ref", "cred://legacy-user-ref"),
        ("password_ref", "cred://legacy-pass-ref"),
    ])
}

fn server(h: &AppHarness) -> Server {
    Server {
        endpoints: vec![Endpoint {
            scheme: Scheme::Http,
            host: "127.0.0.1".into(),
            port: h.mock_port(),
        }],
    }
}

fn create_request(h: &AppHarness, alias: &str, auth: AuthConfig) -> CreateUpstreamRequest {
    CreateUpstreamRequest::builder(server(h), HTTP_PROTOCOL_ID)
        .alias(alias)
        .headers(HeadersConfig {
            request: Some(RequestHeaderRules {
                passthrough: PassthroughMode::All,
                ..Default::default()
            }),
            response: None,
        })
        .auth(auth)
        .build()
}

/// An upstream with the plugin and a `GET` route to the mock API.
async fn upstream(h: &AppHarness, guard: &MockGuard, alias: &str) {
    let ctx = h.security_context().clone();
    let upstream = h
        .facade()
        .create_upstream(ctx.clone(), create_request(h, alias, valid_auth()))
        .await
        .expect("upstream created");
    h.facade()
        .create_route(
            ctx,
            CreateRouteRequest::builder(
                upstream.id,
                MatchRules {
                    http: Some(HttpMatch {
                        methods: vec![HttpMethod::Get],
                        path: guard.path(API),
                        query_allowlist: vec![],
                        path_suffix_mode: PathSuffixMode::Disabled,
                    }),
                    grpc: None,
                },
            )
            .build(),
        )
        .await
        .expect("route created");
}

async fn proxy(
    h: &AppHarness,
    guard: &MockGuard,
    alias: &str,
) -> Result<StatusCode, CanonicalError> {
    let request = http::Request::builder()
        .method(Method::GET)
        .uri(format!("/{alias}{}", guard.path(API)))
        .header(http::header::AUTHORIZATION, "Bearer client-token")
        .body(Body::Empty)
        .unwrap();
    h.facade()
        .proxy_request(h.security_context().clone(), request)
        .await
        .map(|r| r.status())
}

/// The `Authorization` lines of each request the upstream received.
async fn received_authorization(guard: &MockGuard) -> Vec<Vec<String>> {
    guard
        .recorded_requests()
        .await
        .iter()
        .map(|r| {
            r.headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                .map(|(_, v)| v.clone())
                .collect()
        })
        .collect()
}

/// Scenario 9.3: the header built from the stored pair replaces the client's
/// own `Authorization`, both secrets are read as the caller on every request
/// (a rotated password is used at once), and no log line shows a value, the
/// encoded pair or a reference.
#[tokio::test]
async fn the_header_is_built_from_the_credential_store_and_never_logged() {
    let (logs, _guard) = Logs::capture();
    let store = store("Aladdin", "open sesame");
    let h = harness(&store).await;
    let guard = mock_api();
    upstream(&h, &guard, "basic-inject").await;

    store.clear_gets();
    assert_eq!(
        proxy(&h, &guard, "basic-inject").await.unwrap(),
        StatusCode::OK
    );
    let gets = store.gets();
    assert_eq!(gets.len(), 2, "one read per secret: {gets:?}");

    store.set_value(PASS_REF, "rotated");
    assert_eq!(
        proxy(&h, &guard, "basic-inject").await.unwrap(),
        StatusCode::OK
    );
    assert_eq!(
        received_authorization(&guard).await,
        [
            ["Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ=="],
            ["Basic QWxhZGRpbjpyb3RhdGVk"],
        ]
    );

    let logs = logs.take();
    assert!(
        logs.contains("executing auth plugin"),
        "the capture sees the gateway's events"
    );
    for leak in [
        "Aladdin",
        "open sesame",
        "QWxhZGRpbjpvcGVuIHNlc2FtZQ",
        "QWxhZGRpbjpyb3RhdGVk",
        USER_REF,
        PASS_REF,
    ] {
        assert!(!logs.contains(leak), "a log line shows {leak:?}");
    }
}

/// A secret the header cannot be built from, or one deleted after the write,
/// fails the request before anything is sent. The log names the config key;
/// neither it nor the error shows the value or the reference.
#[tokio::test]
async fn unusable_secrets_stop_the_request() {
    let (logs, _guard) = Logs::capture();
    for (case, username, password, status, reason, key) in [
        (
            "colon",
            &b"hush:hush"[..],
            &b"hush"[..],
            500,
            None,
            "auth.config.username_ref",
        ),
        (
            "control",
            b"hush",
            b"hush\r\nx-injected: 1",
            500,
            None,
            "auth.config.password_ref",
        ),
        (
            "utf8",
            b"hush",
            b"hush\xff",
            401,
            Some("AUTH_PLUGIN_INTERNAL"),
            "auth.config.password_ref",
        ),
    ] {
        let store = store("user", "pass");
        let h = harness(&store).await;
        let guard = mock_api();
        let alias = format!("basic-bad-{case}");
        upstream(&h, &guard, &alias).await;
        store.set_value(USER_REF, username);
        store.set_value(PASS_REF, password);
        logs.take();

        let err = proxy(&h, &guard, &alias).await.expect_err(case);
        assert_eq!(err.status_code(), status, "{case}: {err:?}");
        if let Some(expected) = reason {
            match &err {
                CanonicalError::Unauthenticated { ctx, .. } => {
                    assert_eq!(ctx.reason.as_deref(), Some(expected), "{case}");
                }
                other => panic!("{case}: expected Unauthenticated, got {other:?}"),
            }
        }
        let logs = logs.take();
        assert!(logs.contains(key), "{case}: the log names the key: {logs}");
        for leak in ["hush", USER_REF, PASS_REF] {
            assert!(!format!("{err:?}").contains(leak), "{case}: {err:?}");
            assert!(!logs.contains(leak), "{case}: a log line shows {leak:?}");
        }
        assert!(guard.recorded_requests().await.is_empty(), "{case}: sent");
    }
}

/// A subject that cannot read the password gets 401
/// `AUTH_CREDENTIAL_NOT_FOUND`: the secrets are read as the caller, not as
/// the upstream's owner (scenario 9.7).
#[tokio::test]
async fn secrets_are_read_as_the_caller() {
    let store = Arc::new(CredStoreSpy::empty());
    let h = harness(&store).await;
    let owner = h.security_context().subject_id();
    store.add_secret(SpySecret::new(USER_REF, "user"));
    store.add_secret(SpySecret::new(PASS_REF, "pass").private_to(owner));
    let guard = mock_api();
    upstream(&h, &guard, "basic-caller").await;

    let other = toolkit_security::SecurityContext::builder()
        .subject_tenant_id(h.security_context().subject_tenant_id())
        .subject_id(uuid::Uuid::new_v4())
        .build()
        .unwrap();
    let request = http::Request::builder()
        .method(Method::GET)
        .uri(format!("/basic-caller{}", guard.path(API)))
        .body(Body::Empty)
        .unwrap();
    match h.facade().proxy_request(other, request).await.map(|_| ()) {
        Err(CanonicalError::Unauthenticated { ctx, .. }) => {
            assert_eq!(ctx.reason.as_deref(), Some("AUTH_CREDENTIAL_NOT_FOUND"));
        }
        other => panic!("expected Unauthenticated, got {other:?}"),
    }
    assert!(guard.recorded_requests().await.is_empty());
}

/// Create and update refuse a config without either reference, a malformed
/// reference and one the store does not hold, naming the key and never the
/// reference.
#[tokio::test]
async fn invalid_configs_are_refused_on_create_and_update() {
    let store = store("user", "pass");
    let h = harness(&store).await;
    let ctx = h.security_context().clone();
    let stored = h
        .facade()
        .create_upstream(
            ctx.clone(),
            create_request(&h, "basic-stored", valid_auth()),
        )
        .await
        .unwrap();

    let user = ("username_ref", "cred://legacy-user-ref");
    let pass = ("password_ref", "cred://legacy-pass-ref");
    let required = Some(oagw_sdk::field::REQUIRED);
    let validation = Some(oagw_sdk::field::VALIDATION);
    // `None`: a well-formed reference the store does not hold, a precondition.
    for (entries, field, reason) in [
        (vec![pass], "auth.config.username_ref", required),
        (vec![user], "auth.config.password_ref", required),
        (
            vec![("username_ref", "cred://hush/ref"), pass],
            "auth.config.username_ref",
            validation,
        ),
        (
            vec![user, ("password_ref", "cred://hush/ref")],
            "auth.config.password_ref",
            validation,
        ),
        (
            vec![("username_ref", "cred://hush-ref"), pass],
            "auth.config.username_ref",
            None,
        ),
        (
            vec![user, ("password_ref", "cred://hush-ref")],
            "auth.config.password_ref",
            None,
        ),
    ] {
        let created = h
            .facade()
            .create_upstream(
                ctx.clone(),
                create_request(&h, "basic-refused", basic(&entries)),
            )
            .await
            .map(|_| ());
        let updated = h
            .facade()
            .update_upstream(
                ctx.clone(),
                stored.id,
                UpdateUpstreamRequest::builder(server(&h), HTTP_PROTOCOL_ID)
                    .alias("basic-stored")
                    .auth(basic(&entries))
                    .build(),
            )
            .await
            .map(|_| ());
        for (write, result) in [("create", created), ("update", updated)] {
            let err = result.expect_err(write);
            assert!(!format!("{err:?}").contains("hush"), "{write}: {err:?}");
            match (&err, reason) {
                (
                    CanonicalError::InvalidArgument {
                        ctx:
                            toolkit_canonical_errors::InvalidArgument::FieldViolations {
                                field_violations,
                            },
                        ..
                    },
                    Some(reason),
                ) => {
                    let got: Vec<_> = field_violations
                        .iter()
                        .map(|v| (v.field.as_str(), v.reason.as_str()))
                        .collect();
                    assert_eq!(got, [(field, reason)], "{write}");
                }
                (CanonicalError::FailedPrecondition { ctx, .. }, None) => {
                    let got: Vec<_> = ctx.violations.iter().map(|v| v.subject.as_str()).collect();
                    assert_eq!(got, [field], "{write}");
                }
                _ => panic!("{write} {field} {reason:?}: {err:?}"),
            }
        }
    }
}

/// `X-OAGW-Secret-Ref` belongs to the API-key plugin's `request_ref` mode
/// (ADR-0022): it does not select the password, the request is refused.
#[tokio::test]
async fn a_request_secret_ref_is_refused() {
    let store = store("user", "pass");
    store.add_secret(SpySecret::new("other-pass", "other"));
    let h = harness(&store).await;
    let guard = mock_api();
    upstream(&h, &guard, "basic-request-ref").await;
    store.clear_gets();

    let request = http::Request::builder()
        .method(Method::GET)
        .uri(format!("/basic-request-ref{}", guard.path(API)))
        .header("x-oagw-secret-ref", "cred://other-pass")
        .body(Body::Empty)
        .unwrap();
    let result = h
        .facade()
        .proxy_request(h.security_context().clone(), request)
        .await
        .map(|_| ());
    match result {
        Err(CanonicalError::InvalidArgument {
            ctx: toolkit_canonical_errors::InvalidArgument::FieldViolations { field_violations },
            ..
        }) => assert_eq!(
            field_violations[0].reason,
            oagw_sdk::field::SECRET_REF_NOT_ALLOWED
        ),
        other => panic!("expected SECRET_REF_NOT_ALLOWED, got {other:?}"),
    }
    assert!(store.gets().is_empty(), "nothing is read");
    assert!(guard.recorded_requests().await.is_empty());
}
