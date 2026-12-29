//! The request deadline over an auth plugin's `authenticate`, through the
//! in-process SDK, which has no outer timeout: a backend that never answers
//! ends the request at `proxy_timeout_secs`, under the name of the backend,
//! and nothing reaches the upstream.

use std::sync::Arc;
use std::time::Duration;

use http::{Method, StatusCode};
use oagw_sdk::reason::{timeout, unavailable};
use oagw_sdk::{
    AuthConfig, Body, CircuitBreakerConfig, CreateRouteRequest, CreateUpstreamRequest, Endpoint,
    HTTP_PROTOCOL_ID, HttpMatch, HttpMethod, MatchRules, PathSuffixMode, Scheme, Server,
    SharingMode,
};
use serde_json::{Value, json};
use toolkit_canonical_errors::{CanonicalError, Problem};

use crate::domain::gts_helpers::{
    APIKEY_AUTH_PLUGIN_ID, BASIC_AUTH_PLUGIN_ID, OAUTH2_CLIENT_CRED_AUTH_PLUGIN_ID,
    OAUTH2_CLIENT_CRED_BASIC_AUTH_PLUGIN_ID,
};
use crate::domain::plugin::{AuthContext, AuthPlugin, PluginError};
use crate::infra::proxy::credstore_spy::{CredStoreSpy, SpySecret};
#[cfg(not(feature = "fips"))]
use crate::test_support::MockStreamEnd;
use crate::test_support::{AppHarness, AppHarnessBuilder, MockBody, MockGuard, MockResponse};

const API: &str = "/v1/data";
const TOKEN: &str = "/oauth/token";
const ALIAS: &str = "auth-deadline";
/// Part of every reference below, so a leak is easy to look for.
const REF_MARK: &str = "hidden-ref";

struct Fx {
    h: AppHarness,
    store: Arc<CredStoreSpy>,
    guard: MockGuard,
}

impl Fx {
    async fn new(
        store: CredStoreSpy,
        harness: impl FnOnce(AppHarnessBuilder) -> AppHarnessBuilder,
    ) -> Self {
        let store = Arc::new(store);
        let h = harness(AppHarness::builder().with_credstore(store.clone()))
            .build()
            .await;
        let mut guard = MockGuard::new();
        guard.mock("GET", API, ok(json!({"ok": true})));
        Self { h, store, guard }
    }

    /// An upstream with `plugin` and a breaker that opens on one failure.
    async fn upstream(&self, plugin: &str, config: &[(&str, String)]) {
        let ctx = self.h.security_context().clone();
        let server = Server {
            endpoints: vec![Endpoint {
                scheme: Scheme::Http,
                host: "127.0.0.1".into(),
                port: self.h.mock_port(),
            }],
        };
        let config = config
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect();
        let upstream = self
            .h
            .facade()
            .create_upstream(
                ctx.clone(),
                CreateUpstreamRequest::builder(server, HTTP_PROTOCOL_ID)
                    .alias(ALIAS)
                    .auth(AuthConfig {
                        plugin_type: plugin.into(),
                        sharing: SharingMode::Private,
                        config: Some(config),
                    })
                    .circuit_breaker(CircuitBreakerConfig {
                        failure_threshold: 1,
                        timeout_seconds: 60,
                        ..CircuitBreakerConfig::default()
                    })
                    .build(),
            )
            .await
            .expect("upstream created");
        let rules = MatchRules {
            http: Some(HttpMatch {
                methods: vec![HttpMethod::Get],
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

    async fn apikey_upstream(&self) {
        self.upstream(APIKEY_AUTH_PLUGIN_ID, &apikey_config()).await;
    }

    async fn get(&self) -> Result<StatusCode, CanonicalError> {
        let req = http::Request::builder()
            .method(Method::GET)
            .uri(format!("/{ALIAS}{}", self.guard.path(API)))
            .body(Body::Empty)
            .unwrap();
        let ctx = self.h.security_context().clone();
        let response = self.h.facade().proxy_request(ctx, req).await?;
        Ok(response.status())
    }

    /// The requests the upstream received, without the token requests.
    async fn upstream_requests(&self) -> usize {
        let api = self.guard.path(API);
        let recorded = self.guard.recorded_requests().await;
        recorded.iter().filter(|r| r.uri == api).count()
    }
}

fn ok(body: Value) -> MockResponse {
    MockResponse {
        status: 200,
        headers: vec![],
        body: MockBody::Json(body),
    }
}

fn store() -> CredStoreSpy {
    CredStoreSpy::with_entries(vec![
        SpySecret::new("hidden-ref-key", "sk-1"),
        SpySecret::new("hidden-ref-id", "client"),
        SpySecret::new("hidden-ref-secret", "secret"),
    ])
}

fn apikey_config() -> Vec<(&'static str, String)> {
    vec![
        ("header", "authorization".into()),
        ("secret_ref", "cred://hidden-ref-key".into()),
    ]
}

fn basic_config() -> Vec<(&'static str, String)> {
    vec![
        ("username_ref", "cred://hidden-ref-id".into()),
        ("password_ref", "cred://hidden-ref-secret".into()),
    ]
}

fn oauth2_config(token_endpoint: String) -> Vec<(&'static str, String)> {
    vec![
        ("token_endpoint", token_endpoint),
        ("client_id_ref", "cred://hidden-ref-id".into()),
        ("client_secret_ref", "cred://hidden-ref-secret".into()),
    ]
}

/// The status and `context.reason` the caller gets.
fn outcome(err: &CanonicalError) -> (u16, String) {
    let problem = serde_json::to_value(Problem::from(err.clone())).unwrap();
    assert!(!problem.to_string().contains(REF_MARK), "{problem}");
    let reason = problem["context"]["reason"].as_str().unwrap_or_default();
    (err.status_code(), reason.to_owned())
}

/// A store that never answers is 503 `CREDENTIAL_STORE_UNAVAILABLE` at the
/// request deadline for every plugin that reads it, also for the OAuth2
/// ones. The log names the config key, never the reference. It is not the
/// upstream's failure: the breaker, which opens on one, stays closed.
#[tokio::test]
#[tracing_test::traced_test]
async fn a_store_that_never_answers_ends_at_the_request_deadline() {
    const TIMEOUT: Duration = Duration::from_secs(20);
    for (plugin, key) in [
        (APIKEY_AUTH_PLUGIN_ID, "secret_ref"),
        (BASIC_AUTH_PLUGIN_ID, "username_ref"),
        (OAUTH2_CLIENT_CRED_AUTH_PLUGIN_ID, "client_id_ref"),
        (OAUTH2_CLIENT_CRED_BASIC_AUTH_PLUGIN_ID, "client_id_ref"),
    ] {
        let mut fx = Fx::new(store(), |b| b.with_request_timeout(TIMEOUT)).await;
        fx.guard.mock(
            "POST",
            TOKEN,
            ok(json!({"access_token": "t", "expires_in": 3600, "token_type": "Bearer"})),
        );
        let (config, fetches_token) = match plugin {
            APIKEY_AUTH_PLUGIN_ID => (apikey_config(), false),
            BASIC_AUTH_PLUGIN_ID => (basic_config(), false),
            _ => {
                let port = fx.h.mock_port();
                let endpoint = format!("http://127.0.0.1:{port}{}", fx.guard.path(TOKEN));
                (oauth2_config(endpoint), true)
            }
        };
        fx.upstream(plugin, &config).await;

        // A write reads the store too, so it stalls only now.
        fx.store.set_stalled(true);
        tokio::time::pause();
        let start = tokio::time::Instant::now();
        let err = fx.get().await.unwrap_err();
        let elapsed = start.elapsed();
        tokio::time::resume();

        assert_eq!(
            outcome(&err),
            (503, unavailable::CREDENTIAL_STORE_UNAVAILABLE.into()),
            "{plugin}"
        );
        assert!(
            (TIMEOUT..TIMEOUT + Duration::from_secs(1)).contains(&elapsed),
            "{plugin}: {elapsed:?}"
        );
        assert!(logs_contain(&format!(
            "credential store unavailable for auth.config.{key}: no answer"
        )));
        assert!(
            fx.guard.recorded_requests().await.is_empty(),
            "{plugin}: nothing sent"
        );

        // The token request needs the plaintext client, which a FIPS build
        // refuses.
        if !fetches_token || cfg!(not(feature = "fips")) {
            fx.store.set_stalled(false);
            assert_eq!(fx.get().await.unwrap(), StatusCode::OK, "{plugin}");
        }
    }
    assert!(!logs_contain(REF_MARK));
}

/// An identity provider that stops answering is not taken for the credential
/// store: 503 `IDENTITY_PROVIDER_UNAVAILABLE`. It sends the response head
/// and then no body, which the token client's own timeout does not cover.
#[cfg(not(feature = "fips"))]
#[tokio::test]
async fn a_stalled_identity_provider_keeps_its_own_reason() {
    let timeout = Duration::from_millis(500);
    let mut fx = Fx::new(store(), |b| b.with_request_timeout(timeout)).await;
    fx.guard.mock(
        "POST",
        TOKEN,
        MockResponse {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: MockBody::Stream {
                chunks: vec!["{".into()],
                end: MockStreamEnd::Hold,
            },
        },
    );
    let port = fx.h.mock_port();
    let token_endpoint = format!("http://127.0.0.1:{port}{}", fx.guard.path(TOKEN));
    fx.upstream(
        OAUTH2_CLIENT_CRED_AUTH_PLUGIN_ID,
        &oauth2_config(token_endpoint),
    )
    .await;

    let limit = Duration::from_secs(20);
    let err = tokio::time::timeout(limit, fx.get())
        .await
        .expect("bounded by the request deadline")
        .unwrap_err();
    assert_eq!(
        outcome(&err),
        (503, unavailable::IDENTITY_PROVIDER_UNAVAILABLE.into())
    );
    assert_eq!(fx.guard.recorded_requests().await.len(), 1, "token request");
    assert_eq!(fx.upstream_requests().await, 0);
}

/// A plugin that waits on neither backend is a plain request timeout, with
/// nothing sent.
#[tokio::test]
async fn a_plugin_stuck_elsewhere_is_a_request_timeout() {
    struct Stuck;
    #[async_trait::async_trait]
    impl AuthPlugin for Stuck {
        async fn authenticate(&self, _ctx: &mut AuthContext) -> Result<(), PluginError> {
            std::future::pending().await
        }
    }
    let fx = Fx::new(store(), |b| {
        b.with_auth_plugin(APIKEY_AUTH_PLUGIN_ID, Arc::new(Stuck))
    })
    .await;
    fx.apikey_upstream().await;
    tokio::time::pause();
    let err = fx.get().await.unwrap_err();
    tokio::time::resume();
    assert_eq!(outcome(&err), (504, timeout::REQUEST_NOT_SENT.into()));
    assert_eq!(fx.upstream_requests().await, 0);
}

/// `authenticate` shares the request timeout with the exchange, as the
/// `request_ref` read does. When a slow store used up most of it, the
/// deadline hit is not counted against the upstream.
#[tokio::test]
async fn a_slow_store_shares_the_deadline_and_does_not_open_the_circuit() {
    const READ: Duration = Duration::from_millis(1000);
    const TIMEOUT: Duration = Duration::from_millis(1600);
    let mut fx = Fx::new(store().answering_after(READ), |b| {
        b.with_request_timeout(TIMEOUT)
    })
    .await;
    fx.apikey_upstream().await;
    for i in 1..=2 {
        let _hold = fx.guard.mock_gated("GET", API, ok(json!({})));
        let start = std::time::Instant::now();
        let err = fx.get().await.unwrap_err();
        let elapsed = start.elapsed();
        assert_eq!(err.status_code(), 504, "request {i}");
        // One TIMEOUT, not READ plus TIMEOUT.
        let bound = TIMEOUT + READ / 2;
        assert!(elapsed < bound, "{elapsed:?} >= {bound:?}");
        assert_eq!(fx.upstream_requests().await, i, "the circuit is closed");
    }
}
