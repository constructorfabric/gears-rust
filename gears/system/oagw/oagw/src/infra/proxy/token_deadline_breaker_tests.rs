//! The circuit breaker against a dead upstream when an OAuth2
//! client-credentials token fetch runs inside the request deadline. A
//! deadline hit counts only when the gateway's own steps used at most a tenth
//! of the timeout, so a slow fetch is not counted; the requests that find the
//! token cached are, and they open the breaker. This must hold for a token
//! that lives shorter than the plugin's 30 s safety margin too.
//!
//! The token endpoint and the upstream both sit on the test's mock server.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::Method;
use oagw_sdk::{
    AuthConfig, Body, CircuitBreakerConfig, CreateRouteRequest, CreateUpstreamRequest, Endpoint,
    HTTP_PROTOCOL_ID, HttpMatch, HttpMethod, MatchRules, PathSuffixMode, Scheme, Server,
    SharingMode,
};
use serde_json::json;
use toolkit_security::SecurityContext;

use crate::domain::gts_helpers::OAUTH2_CLIENT_CRED_AUTH_PLUGIN_ID;
use crate::infra::proxy::credstore_spy::{CredStoreSpy, SpySecret};
use crate::test_support::{AppHarness, MockBody, MockGuard, MockResponse};

const API: &str = "/v1/data";
const TOKEN: &str = "/oauth/token";
const TIMEOUT: Duration = Duration::from_millis(500);
/// A slow token fetch: 200 ms of a 500 ms request deadline.
const SLOW_STEP: Duration = Duration::from_millis(200);

struct TokFx {
    h: AppHarness,
    guard: MockGuard,
}

impl TokFx {
    async fn new() -> Self {
        let store = CredStoreSpy::with_entries(vec![
            SpySecret::new("hidden-ref-id", "client"),
            SpySecret::new("hidden-ref-secret", "secret"),
        ]);
        let h = AppHarness::builder()
            .with_credstore(Arc::new(store))
            .with_request_timeout(TIMEOUT)
            .build()
            .await;
        Self {
            h,
            guard: MockGuard::new(),
        }
    }

    fn ctx(&self) -> SecurityContext {
        self.h.security_context().clone()
    }

    /// A private oauth2 client-cred upstream with a breaker that opens after
    /// `failure_threshold` failures and stays open `open_for` seconds; the
    /// route accepts `methods`.
    async fn upstream(
        &self,
        token_url: String,
        open_for: u32,
        failure_threshold: u32,
        methods: Vec<HttpMethod>,
    ) {
        let ctx = self.ctx();
        let server = Server {
            endpoints: vec![Endpoint {
                scheme: Scheme::Http,
                host: "127.0.0.1".into(),
                port: self.h.mock_port(),
            }],
        };
        let config = vec![
            ("token_endpoint".to_owned(), token_url),
            (
                "client_id_ref".to_owned(),
                "cred://hidden-ref-id".to_owned(),
            ),
            (
                "client_secret_ref".to_owned(),
                "cred://hidden-ref-secret".to_owned(),
            ),
        ]
        .into_iter()
        .collect();
        let upstream = self
            .h
            .facade()
            .create_upstream(
                ctx.clone(),
                CreateUpstreamRequest::builder(server, HTTP_PROTOCOL_ID)
                    .alias("token-breaker")
                    .auth(AuthConfig {
                        plugin_type: OAUTH2_CLIENT_CRED_AUTH_PLUGIN_ID.into(),
                        sharing: SharingMode::Private,
                        config: Some(config),
                    })
                    .circuit_breaker(CircuitBreakerConfig {
                        sharing: SharingMode::Private,
                        failure_threshold,
                        timeout_seconds: open_for,
                        success_threshold: 1,
                        ..CircuitBreakerConfig::default()
                    })
                    .build(),
            )
            .await
            .expect("upstream created");
        let rules = MatchRules {
            http: Some(HttpMatch {
                methods,
                path: self.guard.path(API),
                query_allowlist: vec![],
                path_suffix_mode: PathSuffixMode::Disabled,
            }),
            grpc: None,
        };
        self.h
            .facade()
            .create_route(ctx, CreateRouteRequest::builder(upstream.id, rules).build())
            .await
            .expect("route created");
    }

    async fn proxy(&self, ctx: &SecurityContext, req: http::Request<Body>) -> (String, Duration) {
        let start = std::time::Instant::now();
        match self.h.facade().proxy_request(ctx.clone(), req).await {
            Ok(resp) => (format!("{}", resp.status().as_u16()), start.elapsed()),
            Err(err) => (
                format!("{} {}", err.status_code(), err.title()),
                start.elapsed(),
            ),
        }
    }

    async fn get(&self, ctx: &SecurityContext) -> (String, Duration) {
        let req = http::Request::builder()
            .method(Method::GET)
            .uri(format!("/token-breaker{}", self.guard.path(API)))
            .body(Body::Empty)
            .unwrap();
        self.proxy(ctx, req).await
    }

    async fn post_streamed(&self, ctx: &SecurityContext) -> (String, Duration) {
        let chunks = futures_util::stream::iter([
            Ok::<_, oagw_sdk::body::BoxError>(Bytes::from_static(b"{\"k\":")),
            Ok(Bytes::from_static(b"2}")),
        ]);
        let req = http::Request::post(format!("/token-breaker{}", self.guard.path(API)))
            .header("content-type", "application/json")
            .body(Body::Stream(Box::pin(chunks)))
            .unwrap();
        self.proxy(ctx, req).await
    }
}

async fn call(
    fut: impl std::future::Future<Output = (String, Duration)>,
    i: usize,
) -> (String, Duration) {
    tokio::time::timeout(Duration::from_secs(10), fut)
        .await
        .unwrap_or_else(|_| panic!("call {i} did not end within 10 s"))
}

fn token_ok() -> MockResponse {
    MockResponse {
        status: 200,
        headers: vec![("content-type".into(), "application/json".into())],
        body: MockBody::Json(
            json!({"access_token": "t", "expires_in": 3600, "token_type": "Bearer"}),
        ),
    }
}

/// A token that lives 20 s, under the plugin's 30 s safety margin.
fn token_short() -> MockResponse {
    MockResponse {
        status: 200,
        headers: vec![("content-type".into(), "application/json".into())],
        body: MockBody::Json(
            json!({"access_token": "s", "expires_in": 20, "token_type": "Bearer"}),
        ),
    }
}

/// `n` upstream answers whose head is held until the sender fires, one per
/// request, so every request ends at the deadline however many callers ask.
/// The senders must stay alive for the whole test (a dropped sender is a
/// connection abort).
fn hanging_seq(n: usize) -> (Vec<MockResponse>, Vec<tokio::sync::oneshot::Sender<()>>) {
    let mut responses = Vec::new();
    let mut gates = Vec::new();
    for _ in 0..n {
        let (tx, rx) = tokio::sync::oneshot::channel();
        responses.push(MockResponse {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: MockBody::Channel {
                body: Box::new(MockBody::Json(json!({"ok": true}))),
                gate: Arc::new(tokio::sync::Mutex::new(Some(rx))),
            },
        });
        gates.push(tx);
    }
    (responses, gates)
}

/// Releases one gated response after `d`.
fn release_after(gate: tokio::sync::oneshot::Sender<()>, d: Duration) {
    tokio::spawn(async move {
        tokio::time::sleep(d).await;
        let _ = gate.send(());
    });
}

fn to_deadline(row: &(String, Duration), what: &str) {
    assert!(
        row.0.starts_with("504"),
        "{what}: must end at the request deadline, got {} {:?}",
        row.0,
        row.1
    );
    assert!(
        row.1 >= TIMEOUT * 8 / 10,
        "{what}: must run to the deadline, got {:?}",
        row.1
    );
}

fn shed_fast(row: &(String, Duration), what: &str) {
    assert!(
        row.0.starts_with("503"),
        "{what}: the breaker must reject fast, got {} {:?}",
        row.0,
        row.1
    );
    assert!(
        row.1 < TIMEOUT / 2,
        "{what}: must be a fast breaker rejection, got {:?}",
        row.1
    );
}

/// The first request pays a slow token fetch, later requests use the cached
/// token. Call 1 runs to the deadline; by call 3 the breaker must shed the
/// dead upstream.
#[tokio::test]
async fn slow_token_then_cached_dead_upstream_still_sheds() {
    let mut fx = TokFx::new().await;
    let port = fx.h.mock_port();
    let gate = fx.guard.mock_gated("POST", TOKEN, token_ok());
    release_after(gate, SLOW_STEP);
    let (hangs, _gates) = hanging_seq(3);
    fx.guard.mock_sequence("GET", API, hangs);
    let ctx = fx.ctx();
    fx.upstream(
        format!("http://127.0.0.1:{port}{}", fx.guard.path(TOKEN)),
        60,
        1,
        vec![HttpMethod::Get],
    )
    .await;
    let c1 = call(fx.get(&ctx), 1).await;
    call(fx.get(&ctx), 2).await;
    let c3 = call(fx.get(&ctx), 3).await;
    to_deadline(&c1, "control call1");
    shed_fast(&c3, "control call3");
}

/// The same with a token that lives 20 s: it is cached as well, so the second
/// request counts. The token endpoint would be slow for every fetch.
#[tokio::test]
async fn short_lived_token_dead_upstream_still_sheds() {
    let mut fx = TokFx::new().await;
    let port = fx.h.mock_port();
    let (hangs, _gates) = hanging_seq(3);
    fx.guard.mock_sequence("GET", API, hangs);
    let ctx = fx.ctx();
    fx.upstream(
        format!("http://127.0.0.1:{port}{}", fx.guard.path(TOKEN)),
        60,
        1,
        vec![HttpMethod::Get],
    )
    .await;
    for i in 1..=3 {
        let gate = fx.guard.mock_gated("POST", TOKEN, token_short());
        release_after(gate, SLOW_STEP);
        let row = call(fx.get(&ctx), i).await;
        if i == 1 {
            to_deadline(&row, "short-lived call1");
        }
        if i == 3 {
            shed_fast(&row, "short-lived call3");
        }
    }
}

/// The short-lived token with a streamed POST body.
#[tokio::test]
async fn short_lived_token_streamed_body_dead_upstream_still_sheds() {
    let mut fx = TokFx::new().await;
    let port = fx.h.mock_port();
    let (hangs, _gates) = hanging_seq(3);
    fx.guard.mock_sequence("POST", API, hangs);
    let ctx = fx.ctx();
    fx.upstream(
        format!("http://127.0.0.1:{port}{}", fx.guard.path(TOKEN)),
        60,
        1,
        vec![HttpMethod::Post],
    )
    .await;
    for i in 1..=3 {
        let gate = fx.guard.mock_gated("POST", TOKEN, token_short());
        release_after(gate, SLOW_STEP);
        let row = call(fx.post_streamed(&ctx), i).await;
        if i == 1 {
            to_deadline(&row, "body call1");
        }
        if i == 3 {
            shed_fast(&row, "body call3");
        }
    }
}
