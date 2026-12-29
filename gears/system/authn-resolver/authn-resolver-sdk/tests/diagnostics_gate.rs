#![cfg(feature = "rest-client")]
#![allow(clippy::expect_used)]
//! Both REST clients and the bearer adapter must preserve error categories
//! without exposing secrets in results, diagnostics or logs. The peer echoes
//! a synthetic secret in errors and even in a `200` outcome tag. Exchange
//! also checks the rejected token and its digest.
//!
//! Run alone on a current-thread runtime to capture SDK and transport events.
//! Control events verify capture. Assert only booleans to keep failures safe.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use authn_resolver_sdk::{
    AuthNResolverApi, AuthNResolverApiRestClient, AuthNResolverApiRestResolvingClient,
    AuthNResolverBearerAuthenticator, AuthenticationRequest, ClientCredentialsRequest, TokenSha256,
};
use axum::routing::post;
use secrecy::SecretString;
use serde_json::json;
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_contract::runtime::resolving::{EndpointResolver, ResolveError};
use toolkit_contract::wiring::ClientTuning;
use toolkit_security::{AuthNError, BearerAuthenticator as _, PlatformSecurityContext};

const SENTINEL: &str = "peer-secret-sentinel-5521";
/// The bearer adapter's fixed text for any non-transient failure.
const ADAPTER_TEXT: &str = "authentication failed";

/// A peer answering both routes with `status`, `content_type` and `body`, plus `extra`
/// headers.
async fn failing_peer(
    status: u16,
    content_type: &'static str,
    body: String,
    extra: &'static [(&'static str, &'static str)],
) -> String {
    let answer = move || {
        let body = body.clone();
        async move {
            let mut response = axum::response::Response::builder()
                .status(status)
                .header("content-type", content_type);
            for (name, value) in extra {
                response = response.header(*name, *value);
            }
            response
                .body(axum::body::Body::from(body))
                .expect("a response")
        }
    };
    let app = axum::Router::new()
        .route("/authn-resolver/v1/authenticate", post(answer.clone()))
        .route(
            "/authn-resolver/v1/exchange-client-credentials",
            post(answer),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    format!("http://{addr}")
}

/// A log writer into memory only: nothing captured reaches stdout or stderr, so a failing
/// run never prints what it caught.
struct Memory(&'static Mutex<Vec<u8>>);

impl std::io::Write for Memory {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("buffer").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A directory with one fixed endpoint.
struct Fixed(String);

#[async_trait]
impl EndpointResolver for Fixed {
    async fn resolve_endpoint(&self, _gear: &str) -> Result<Option<String>, ResolveError> {
        Ok(Some(self.0.clone()))
    }
}

/// Both public clients on `endpoint`, each new (an empty cache).
fn clients(endpoint: &str) -> [(&'static str, Arc<dyn AuthNResolverApi>); 2] {
    [
        (
            "fixed",
            Arc::new(
                AuthNResolverApiRestClient::new(
                    ClientConfig::new(endpoint).with_require_tls(false),
                )
                .expect("client"),
            ),
        ),
        (
            "resolving",
            Arc::new(AuthNResolverApiRestResolvingClient::new(
                Arc::new(Fixed(endpoint.to_owned())),
                "authn-resolver",
                ClientTuning {
                    require_tls: Some(false),
                    ..ClientTuning::default()
                },
            )),
        ),
    ]
}

/// The wire form of the digest of the sentinel, the token the exchange asks to replace.
fn digest() -> String {
    serde_json::to_value(TokenSha256::of(SENTINEL))
        .expect("a digest")
        .as_str()
        .expect("a string")
        .to_owned()
}

/// Whether `text` is free of the sentinel and of its digest.
fn free_of_secrets(text: &str) -> bool {
    !text.contains(SENTINEL) && !text.contains(&digest())
}

/// Whether `value`'s `Debug` form, which includes everything its `Display` shows, is free of
/// the sentinel and its digest.
fn clean(value: &impl std::fmt::Debug) -> bool {
    free_of_secrets(&format!("{value:?}"))
}

/// What a case expects of the SDK result.
#[derive(Clone, Copy)]
enum Category {
    Unauthenticated,
    Unavailable(Option<u64>),
    Internal,
}

impl Category {
    fn matches(self, error: &CanonicalError) -> bool {
        match self {
            Self::Unauthenticated => matches!(error, CanonicalError::Unauthenticated { .. }),
            Self::Unavailable(retry_after_seconds) => {
                matches!(error, CanonicalError::ServiceUnavailable { .. })
                    && error.retry_after_seconds() == retry_after_seconds
            }
            Self::Internal => matches!(error, CanonicalError::Internal { .. }),
        }
    }
}

type Case = (
    &'static str,
    u16,
    &'static str,
    String,
    &'static [(&'static str, &'static str)],
    Category,
);

#[tokio::test]
async fn peer_failure_text_never_reaches_a_result_the_adapter_or_the_logs() {
    let buffer: &'static Mutex<Vec<u8>> = Box::leak(Box::default());
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || Memory(buffer))
        .finish();
    let _scoped = tracing::subscriber::set_default(subscriber);
    tracing::callsite::rebuild_interest_cache();
    tracing::info!(target: "authn_resolver_sdk", "diagnostics-control-sdk");
    tracing::info!(target: "toolkit_http", "diagnostics-control-http");
    tracing::info!(target: "toolkit_contract", "diagnostics-control-contract");

    let problem = json!({
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
        "title": "Unauthenticated",
        "status": 401,
        "detail": SENTINEL,
    });
    let cases: [Case; 8] = [
        (
            "plaintext 401",
            401,
            "text/plain",
            format!("denied: {SENTINEL}"),
            &[],
            Category::Unauthenticated,
        ),
        (
            "canonical 401",
            401,
            "application/problem+json",
            problem.to_string(),
            &[],
            Category::Unauthenticated,
        ),
        (
            "plaintext 500 with misleading timeout text",
            500,
            "text/plain",
            format!("timeout after 1s: HTTP 504: {SENTINEL}"),
            &[],
            Category::Internal,
        ),
        (
            "plaintext 502",
            502,
            "text/plain",
            format!("bad gateway: {SENTINEL}"),
            &[],
            Category::Unavailable(None),
        ),
        (
            "plaintext 504",
            504,
            "text/plain",
            format!("gateway timeout: {SENTINEL}"),
            &[],
            Category::Unavailable(None),
        ),
        (
            "plaintext 503",
            503,
            "text/plain",
            format!("busy: {SENTINEL}"),
            &[],
            Category::Unavailable(None),
        ),
        (
            "plaintext 503 with Retry-After",
            503,
            "text/plain",
            format!("busy: {SENTINEL}"),
            &[("retry-after", "7")],
            Category::Unavailable(Some(7)),
        ),
        (
            "an unknown outcome tag",
            200,
            "application/json",
            json!({ "outcome": SENTINEL }).to_string(),
            &[],
            Category::Internal,
        ),
    ];
    for (name, status, content_type, body, extra, category) in cases {
        let endpoint = failing_peer(status, content_type, body, extra).await;
        for (client, api) in clients(&endpoint) {
            let authenticated = api
                .authenticate(
                    PlatformSecurityContext::outbound_marker(),
                    AuthenticationRequest::new("presented"),
                )
                .await;
            let issued = api
                .exchange_client_credentials(
                    PlatformSecurityContext::outbound_marker(),
                    ClientCredentialsRequest::new("svc", "secret")
                        .replacing(&SecretString::from(SENTINEL)),
                )
                .await;
            let (Err(authn), Err(exchange)) = (&authenticated, &issued) else {
                panic!("{name} via {client}: a failure is never a success");
            };
            assert!(
                clean(authn) && clean(exchange),
                "{name} via {client}: peer text leaked"
            );
            assert!(
                category.matches(authn) && category.matches(exchange),
                "{name} via {client}: the category is kept, for both operations"
            );

            let adapter = AuthNResolverBearerAuthenticator::new(api);
            let mapped = adapter.authenticate("presented").await;
            let expected = match category {
                Category::Unavailable(_) => matches!(mapped, Err(AuthNError::Unavailable)),
                _ => matches!(&mapped, Err(AuthNError::Other(text)) if text == ADAPTER_TEXT),
            };
            assert!(expected, "{name} via {client}: the adapter's fixed answer");
        }
    }

    let captured = String::from_utf8_lossy(&buffer.lock().expect("buffer")).into_owned();
    for control in [
        "diagnostics-control-sdk",
        "diagnostics-control-http",
        "diagnostics-control-contract",
    ] {
        assert!(
            captured.contains(control),
            "the capture records every target"
        );
    }
    assert!(
        free_of_secrets(&captured),
        "no log line carries peer text, the replaced token or its digest"
    );
}
