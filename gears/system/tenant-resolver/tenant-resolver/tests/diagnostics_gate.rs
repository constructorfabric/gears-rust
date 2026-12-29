//! Both REST clients keep the error category and drop the peer's text (tenant-resolver
//! DESIGN §3.3): a peer echoing a synthetic secret in every failure, and in a `200`
//! that does not decode, never gets it into a result, its `Debug`, or the client side's
//! logs.
//!
//! Runs on a current-thread runtime so the scoped subscriber sees the SDK and
//! transport events; control events prove the capture works. Only booleans are
//! asserted, so a failing run never prints what it caught.
#![allow(clippy::expect_used)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use tenant_resolver_sdk::{
    GetAncestorsOptions, GetDescendantsOptions, GetRootTenantOptions, GetTenantOptions,
    GetTenantsRequest, IsAncestorOptions, PlatformTenantResolverApi,
    PlatformTenantResolverApiRestClient, PlatformTenantResolverApiRestResolvingClient, TenantId,
    is_tenant_not_found,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::{ClientConfig, RetryConfig};
use toolkit_contract::runtime::resolving::{EndpointResolver, ResolveError};
use toolkit_contract::wiring::{ClientTuning, RetrySettings};
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

const SENTINEL: &str = "peer-secret-sentinel-7731";

/// A peer answering every request with `status`, `content_type`, `body` and `extra`
/// headers, and the count of requests it received.
async fn failing_peer(
    status: u16,
    content_type: &'static str,
    body: String,
    extra: &'static [(&'static str, &'static str)],
) -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let answer = move || {
        let body = body.clone();
        counter.fetch_add(1, Ordering::SeqCst);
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
    let app = axum::Router::new().fallback(answer);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    (format!("http://{addr}"), hits)
}

/// A log writer into memory only: nothing captured reaches stdout or stderr.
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

/// Capture every event of this thread in memory, with one control event per target
/// the gate reads.
fn capture() -> (&'static Mutex<Vec<u8>>, tracing::subscriber::DefaultGuard) {
    let buffer: &'static Mutex<Vec<u8>> = Box::leak(Box::default());
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || Memory(buffer))
        .finish();
    let scoped = tracing::subscriber::set_default(subscriber);
    tracing::callsite::rebuild_interest_cache();
    controls();
    (buffer, scoped)
}

/// One event per target the gate reads, proving the capture sees it.
fn controls() {
    tracing::info!(target: "tenant_resolver_sdk", "diagnostics-control-sdk");
    tracing::info!(target: "toolkit_http", "diagnostics-control-http");
    tracing::info!(target: "toolkit_contract", "diagnostics-control-contract");
}

/// Whether `buffer` recorded every control event, and whether it is free of
/// [`SENTINEL`].
fn inspect(buffer: &Mutex<Vec<u8>>) -> (bool, bool) {
    let captured = String::from_utf8_lossy(&buffer.lock().expect("buffer")).into_owned();
    let controls = [
        "diagnostics-control-sdk",
        "diagnostics-control-http",
        "diagnostics-control-contract",
    ]
    .iter()
    .all(|control| captured.contains(control));
    (controls, !captured.contains(SENTINEL))
}

/// A directory with one fixed endpoint.
struct Fixed(String);

#[async_trait]
impl EndpointResolver for Fixed {
    async fn resolve_endpoint(&self, _gear: &str) -> Result<Option<String>, ResolveError> {
        Ok(Some(self.0.clone()))
    }
}

/// A directory whose lookup fails with text of its own.
struct FailingDirectory;

#[async_trait]
impl EndpointResolver for FailingDirectory {
    async fn resolve_endpoint(&self, gear: &str) -> Result<Option<String>, ResolveError> {
        Err(ResolveError::new(
            gear,
            std::io::Error::other(format!("directory down: {SENTINEL}")),
        ))
    }
}

/// One retry, at once: the retry path (and its log) runs without waiting out a
/// peer's `Retry-After`.
fn fast_retry() -> RetryConfig {
    RetryConfig {
        max_attempts: 2,
        base_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        multiplier: 1.0,
    }
}

/// Both public clients on `endpoint`, new (no circuit breaker state).
fn clients(endpoint: &str) -> [(&'static str, Arc<dyn PlatformTenantResolverApi>); 2] {
    [
        (
            "fixed",
            Arc::new(
                PlatformTenantResolverApiRestClient::new(
                    ClientConfig::new(endpoint).with_retry(fast_retry()),
                )
                .expect("client"),
            ),
        ),
        (
            "resolving",
            Arc::new(PlatformTenantResolverApiRestResolvingClient::new(
                Arc::new(Fixed(endpoint.to_owned())),
                "tenant-resolver",
                ClientTuning {
                    retry: Some(RetrySettings {
                        max_attempts: Some(2),
                        base_delay: Some(Duration::ZERO),
                        max_delay: Some(Duration::ZERO),
                        multiplier: Some(1.0),
                    }),
                    ..ClientTuning::default()
                },
            )),
        ),
    ]
}

/// What a case expects of every operation's result.
#[derive(Clone, Copy)]
enum Category {
    Unauthenticated,
    Unavailable,
    Deadline,
    Internal,
}

impl Category {
    fn matches(self, error: &CanonicalError) -> bool {
        !is_tenant_not_found(error)
            && match self {
                Self::Unauthenticated => matches!(error, CanonicalError::Unauthenticated { .. }),
                Self::Unavailable => matches!(error, CanonicalError::ServiceUnavailable { .. }),
                Self::Deadline => matches!(error, CanonicalError::DeadlineExceeded { .. }),
                Self::Internal => matches!(error, CanonicalError::Internal { .. }),
            }
    }
}

const OPERATIONS: usize = 6;

/// Operation `op` of `api`.
async fn operation(api: &dyn PlatformTenantResolverApi, op: usize) -> Result<(), CanonicalError> {
    let ctx = PlatformSecurityContext::outbound_marker;
    let id = TenantId(Uuid::from_u128(1));
    match op {
        0 => api
            .get_tenant(ctx(), id, GetTenantOptions::new())
            .await
            .map(drop),
        1 => api
            .get_root_tenant(ctx(), GetRootTenantOptions::new())
            .await
            .map(drop),
        2 => api
            .get_tenants(ctx(), GetTenantsRequest::new(vec![id]))
            .await
            .map(drop),
        3 => api
            .get_ancestors(ctx(), id, GetAncestorsOptions::new())
            .await
            .map(drop),
        4 => api
            .get_descendants(ctx(), id, GetDescendantsOptions::new())
            .await
            .map(drop),
        _ => api
            .is_ancestor(ctx(), id, id, IsAncestorOptions::new())
            .await
            .map(drop),
    }
}

/// A canonical Problem of `category` whose every text field is the sentinel.
fn problem(status: u16, category: &str, resource: Option<&str>) -> String {
    let mut body = json!({
        "type": format!("gts://gts.cf.core.errors.err.v1~cf.core.err.{category}.v1~"),
        "title": SENTINEL,
        "status": status,
        "detail": SENTINEL,
    });
    if let Some(resource) = resource {
        body["context"] = json!({ "resource_type": resource, "resource_name": SENTINEL });
    }
    body.to_string()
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
async fn peer_failure_text_never_reaches_a_result_or_the_logs() {
    let (buffer, _scoped) = capture();

    // Statuses keep the toolkit's mapping (only `503` is unavailable; a bare
    // `502` is internal, a `504` a deadline); what the gate holds is the text.
    let cases: [Case; 10] = [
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
            problem(401, "unauthenticated", None),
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
            "canonical 500",
            500,
            "application/problem+json",
            problem(500, "internal", None),
            &[],
            Category::Internal,
        ),
        (
            "plaintext 502",
            502,
            "text/plain",
            format!("bad gateway: {SENTINEL}"),
            &[],
            Category::Internal,
        ),
        (
            "plaintext 503",
            503,
            "text/plain",
            format!("busy: {SENTINEL}"),
            &[("retry-after", "7")],
            Category::Unavailable,
        ),
        (
            "plaintext 504",
            504,
            "text/plain",
            format!("gateway timeout: {SENTINEL}"),
            &[],
            Category::Deadline,
        ),
        (
            "a 404 naming another resource",
            404,
            "application/problem+json",
            problem(404, "not_found", Some(SENTINEL)),
            &[],
            Category::Unavailable,
        ),
        (
            "a plaintext 404",
            404,
            "text/plain",
            format!("no route: {SENTINEL}"),
            &[],
            Category::Unavailable,
        ),
        (
            "a 200 that does not decode",
            200,
            "application/json",
            json!({ "tenant": SENTINEL }).to_string(),
            &[],
            Category::Internal,
        ),
    ];
    for (name, status, content_type, body, extra, category) in cases {
        let (endpoint, hits) = failing_peer(status, content_type, body, extra).await;
        // New clients for every operation: no circuit breaker opens, so every
        // answer is the peer's, and every call is seen to reach it.
        for op in 0..OPERATIONS {
            for (client, api) in clients(&endpoint) {
                let before = hits.load(Ordering::SeqCst);
                let result = operation(api.as_ref(), op).await;
                assert!(
                    hits.load(Ordering::SeqCst) > before,
                    "{name} via {client}: operation {op} reached the peer"
                );
                let Err(error) = result else {
                    panic!("{name} via {client}: a failure is never a success");
                };
                assert!(
                    !format!("{error:?}").contains(SENTINEL),
                    "{name} via {client}: peer text leaked"
                );
                assert!(
                    category.matches(&error),
                    "{name} via {client}: operation {op} keeps the category"
                );
            }
        }
    }

    let (controls, clean) = inspect(buffer);
    assert!(controls, "the capture records every target");
    assert!(clean, "no log line carries peer text");
}

/// A directory lookup failing with text of its own is unavailable, and the text stays
/// out of the result and the logs (`toolkit_contract::runtime::resolving` included).
#[tokio::test]
async fn a_failed_directory_lookup_leaves_no_text() {
    let (buffer, _scoped) = capture();
    let api = PlatformTenantResolverApiRestResolvingClient::new(
        Arc::new(FailingDirectory),
        "tenant-resolver",
        ClientTuning::default(),
    );

    for op in 0..OPERATIONS {
        let error = operation(&api, op)
            .await
            .expect_err("no endpoint, no answer");
        assert!(
            !format!("{error:?}").contains(SENTINEL),
            "a failed lookup: directory text leaked"
        );
        assert!(
            Category::Unavailable.matches(&error),
            "a failed lookup is unavailable"
        );
    }

    let (controls, clean) = inspect(buffer);
    assert!(controls, "the capture records every target");
    assert!(clean, "no log line carries the directory's text");
}
