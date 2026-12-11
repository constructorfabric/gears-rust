#![allow(clippy::expect_used, clippy::panic)]
//! The S2S token cache against a real token endpoint (authn-resolver DESIGN §4.2): POSTs counted at the `IdP` for
//! plain, conditional (`replacing`) and forced (`fresh`) exchanges, concurrent and
//! staggered. Every POST issues a distinct signed token unless a test says otherwise.
//!
//! Overlap is established, not timed: the endpoint holds each POST behind a [`Gate`] until the
//! test releases it, and joining callers are polled to `Pending` while it is held. Issued
//! tokens are compared through [`Issued`], whose `Debug` is redacted, so a failure never prints
//! a credential.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::Poll;
use std::time::Duration;

use authn_resolver_sdk::{
    AuthNResolverPluginBackend, AuthenticationOutcome, AuthenticationRequest,
    ClientCredentialsOutcome, ClientCredentialsRequest,
};
use httpmock::prelude::{HttpMockRequest, HttpMockResponse};
use oidc_authn_plugin::authenticate::OidcAuthNPlugin;
use oidc_authn_plugin::config::S2sConfig;
use secrecy::SecretString;
use serde_json::json;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

pub mod common;

/// How the token endpoint answers.
#[derive(Clone, Copy)]
enum Answer {
    /// A new token per POST.
    Distinct,
    /// The same token on every POST.
    Same,
    /// `503`.
    Unavailable,
}

/// Holds token-endpoint POSTs while closed. Open by default.
#[derive(Clone, Default)]
struct Gate(Arc<(Mutex<bool>, Condvar)>);

impl Gate {
    /// Hold every POST from now on.
    fn hold(&self) {
        *self.0.0.lock().expect("gate") = true;
    }

    /// Let held and later POSTs through.
    fn release(&self) {
        *self.0.0.lock().expect("gate") = false;
        self.0.1.notify_all();
    }

    /// Called by the endpoint: wait while held (bounded, so a failed test never hangs the
    /// mock server).
    fn pass(&self) {
        let (held, released) = &*self.0;
        let guard = held.lock().expect("gate");
        let (_guard, _timed_out) = released
            .wait_timeout_while(guard, Duration::from_secs(10), |held| *held)
            .expect("gate");
    }
}

/// A token endpoint that counts its POSTs (on arrival) and answers each once `gate` lets it.
fn endpoint(
    answer: Answer,
    gate: Gate,
) -> (
    Arc<AtomicUsize>,
    impl Fn(&HttpMockRequest, &str) -> HttpMockResponse + Send + Sync + 'static,
) {
    let posts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&posts);
    // One expiry for the endpoint, so `Answer::Same` signs identical claims every time.
    let exp = common::future_exp();
    let handler = move |req: &HttpMockRequest, issuer: &str| {
        let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
        gate.pass();
        let params = common::form_params(req);
        let serial = match answer {
            Answer::Distinct => n,
            Answer::Same => 0,
            Answer::Unavailable => {
                return common::json_response(503, &json!({ "error": "temporarily_unavailable" }));
            }
        };
        let claims = json!({
            "sub": "550e8400-e29b-41d4-a716-446655440333",
            "iss": issuer,
            "exp": exp,
            "client_id": params.get("client_id").cloned().unwrap_or_default(),
            "tenant_id": "550e8400-e29b-41d4-a716-446655440222",
            "scope": "orders:read",
            "s2s_scope": "orders:write",
            "jti": format!("token-{serial}"),
        });
        common::token_response(&common::sign_jwt(&claims, Some(common::TEST_KID)), 300)
    };
    (posts, handler)
}

/// A plugin whose S2S issuer is `realms/platform` on `server`.
fn plugin_on(
    server: &common::MockOidcServer,
    configure: impl FnOnce(&mut oidc_authn_plugin::config::OidcPluginConfig),
) -> Arc<OidcAuthNPlugin> {
    let issuer = server.issuer("realms/platform");
    let mut plugin_config = common::plugin_config();
    plugin_config.s2s = S2sConfig {
        discovery_url: url::Url::parse(&issuer).expect("issuer URL"),
        ..common::default_s2s_config()
    };
    configure(&mut plugin_config);
    Arc::new(common::build_test_plugin(
        common::base_jwt_validation_config(),
        common::exact_issuer_trust(issuer).expect("trust config"),
        plugin_config,
        oidc_authn_plugin::infra::idp_http::IdpHttpClient::insecure_for_tests(),
    ))
}

/// The plugin over a token endpoint answering `answer`, the endpoint's gate (open) and its
/// POST counter.
struct Platform {
    _server: common::MockOidcServer,
    plugin: Arc<OidcAuthNPlugin>,
    gate: Gate,
    posts: Arc<AtomicUsize>,
}

impl Platform {
    fn new(answer: Answer) -> Self {
        let gate = Gate::default();
        let (posts, handler) = endpoint(answer, gate.clone());
        let server = common::MockOidcServer::spawn_with_token_endpoint(handler).expect("mock IdP");
        let plugin = plugin_on(&server, |_| {});
        Self {
            _server: server,
            plugin,
            gate,
            posts,
        }
    }

    fn posts(&self) -> usize {
        self.posts.load(Ordering::SeqCst)
    }

    /// Wait until the `IdP` has received `n` POSTs.
    async fn until_posts(&self, n: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.posts() < n {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the IdP receives the POST");
    }

    fn call(&self, request: ClientCredentialsRequest) -> Call {
        let plugin = Arc::clone(&self.plugin);
        Box::pin(async move { exchange(&plugin, request).await })
    }
}

type Outcome = Result<ClientCredentialsOutcome, CanonicalError>;
type Call = Pin<Box<dyn Future<Output = Outcome> + Send>>;

fn plain() -> ClientCredentialsRequest {
    ClientCredentialsRequest::new("svc", "secret")
}

async fn exchange(plugin: &OidcAuthNPlugin, request: ClientCredentialsRequest) -> Outcome {
    plugin
        .exchange_client_credentials(PlatformSecurityContext::outbound_marker(), request)
        .await
}

/// An issued bearer, compared by value and printed redacted.
#[derive(Clone, PartialEq, Eq)]
struct Issued(String);

impl fmt::Debug for Issued {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Issued([REDACTED])")
    }
}

impl Issued {
    fn as_str(&self) -> &str {
        &self.0
    }
}

/// The issued bearer. A failure prints the outcome, whose secrets are redacted.
fn token(outcome: Outcome) -> Issued {
    match outcome {
        Ok(ClientCredentialsOutcome::Issued(result)) => Issued(
            result
                .access_token
                .expect("an issued token")
                .expose_secret()
                .to_owned(),
        ),
        other => panic!("expected Issued, got {other:?}"),
    }
}

/// Poll every call repeatedly while the POST is held: each must stay `Pending` (waiting on the
/// issuance in flight), never complete.
async fn park(calls: &mut [Call]) {
    for _ in 0..10 {
        for call in calls.iter_mut() {
            let polled = std::future::poll_fn(|cx| Poll::Ready(call.as_mut().poll(cx))).await;
            assert!(
                polled.is_pending(),
                "a call completed while the POST was held"
            );
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Run parked calls to completion.
async fn finish(calls: Vec<Call>) -> Vec<Outcome> {
    let mut set = tokio::task::JoinSet::new();
    for call in calls {
        set.spawn(call);
    }
    set.join_all().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_plain_exchange_is_one_post() {
    let idp = Platform::new(Answer::Distinct);

    let first = token(exchange(&idp.plugin, plain()).await);
    let second = token(exchange(&idp.plugin, plain()).await);

    assert_eq!(first, second, "the second exchange is a hit");
    assert_eq!(idp.posts(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn simultaneous_conditional_callers_share_one_post() {
    let idp = Platform::new(Answer::Distinct);
    let a = token(exchange(&idp.plugin, plain()).await);
    idp.gate.hold();

    let mut calls: Vec<Call> = (0..8)
        .map(|_| idp.call(plain().replacing(&SecretString::from(a.as_str()))))
        .collect();
    park(&mut calls).await;
    idp.until_posts(2).await;
    park(&mut calls).await;
    idp.gate.release();
    let tokens: Vec<Issued> = finish(calls).await.into_iter().map(token).collect();

    assert!(
        tokens.iter().all(|t| *t != a),
        "every caller gets a replacement"
    );
    assert!(
        tokens.windows(2).all(|w| w[0] == w[1]),
        "the same replacement"
    );
    assert_eq!(idp.posts(), 2, "one POST for A, one for B");
}

/// The first caller reporting A issues B; later callers reporting A (no longer current) get B
/// without a POST.
#[tokio::test(flavor = "multi_thread")]
async fn staggered_conditional_callers_get_the_current_token_without_posting() {
    let idp = Platform::new(Answer::Distinct);
    let a = token(exchange(&idp.plugin, plain()).await);

    let mut tokens = Vec::new();
    for _ in 0..5 {
        tokens.push(token(
            exchange(
                &idp.plugin,
                plain().replacing(&SecretString::from(a.as_str())),
            )
            .await,
        ));
    }

    assert_ne!(tokens[0], a);
    assert!(tokens.iter().all(|t| *t == tokens[0]), "all get B");
    assert_eq!(idp.posts(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_fresh_always_posts_while_a_token_is_cached() {
    let idp = Platform::new(Answer::Distinct);
    let a = token(exchange(&idp.plugin, plain()).await);

    let b = token(exchange(&idp.plugin, plain().with_fresh(true)).await);
    let c = token(exchange(&idp.plugin, plain().with_fresh(true)).await);

    assert!(a != b && b != c && a != c, "each fresh call issues");
    assert_eq!(idp.posts(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_forced_callers_share_one_failure() {
    let idp = Platform::new(Answer::Unavailable);
    idp.gate.hold();

    let mut calls: Vec<Call> = (0..6).map(|_| idp.call(plain().with_fresh(true))).collect();
    park(&mut calls).await;
    idp.until_posts(1).await;
    park(&mut calls).await;
    idp.gate.release();

    for answer in finish(calls).await {
        assert!(
            matches!(answer, Err(CanonicalError::ServiceUnavailable { .. })),
            "{answer:?}"
        );
    }
    assert_eq!(idp.posts(), 1);
}

/// A forced caller arriving while an ordinary miss is at the `IdP` joins that issuance: the plain
/// issuance never completes from the cache, so it serves the forced caller too.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_caller_during_an_ordinary_miss_joins_its_post() {
    let idp = Platform::new(Answer::Distinct);
    idp.gate.hold();
    let ordinary = tokio::spawn(idp.call(plain()));
    idp.until_posts(1).await;

    let mut forced = vec![idp.call(plain().with_fresh(true))];
    park(&mut forced).await;
    idp.gate.release();
    let forced = token(finish(forced).await.remove(0));
    let ordinary = token(ordinary.await.expect("the ordinary call completes"));

    assert_eq!(forced, ordinary);
    assert_eq!(idp.posts(), 1);
}

/// A caller cancelled while its POST is held does not cancel the issuance: the next caller is
/// served by it, with no second POST.
#[tokio::test(flavor = "multi_thread")]
async fn a_caller_cancelled_after_the_post_starts_leaves_the_issuance_running() {
    let idp = Platform::new(Answer::Distinct);
    idp.gate.hold();
    let cancelled = tokio::spawn(idp.call(plain()));
    idp.until_posts(1).await;
    cancelled.abort();
    let aborted = cancelled.await.expect_err("the caller was aborted");
    assert!(aborted.is_cancelled(), "cancelled while the POST is held");

    let mut next = vec![idp.call(plain())];
    park(&mut next).await;
    idp.gate.release();
    token(finish(next).await.remove(0));

    assert_eq!(idp.posts(), 1);
}

/// The `IdP` answering a conditional exchange with the rejected token again: the plugin issues it
/// (the helper turns it into `StillRejected`; see the SDK tests), after exactly one more POST.
#[tokio::test(flavor = "multi_thread")]
async fn the_idp_repeating_the_rejected_token_is_issued_once() {
    let idp = Platform::new(Answer::Same);
    let a = token(exchange(&idp.plugin, plain()).await);

    let again = token(
        exchange(
            &idp.plugin,
            plain().replacing(&SecretString::from(a.as_str())),
        )
        .await,
    );

    assert_eq!(again, a);
    assert_eq!(idp.posts(), 2);
}

/// Different configured scope claims for inbound tokens and S2S tokens: an exchange maps the
/// S2S claim, not the inbound one.
#[tokio::test(flavor = "multi_thread")]
async fn an_exchange_honours_the_s2s_scope_claim() {
    let (posts, handler) = endpoint(Answer::Distinct, Gate::default());
    let server = common::MockOidcServer::spawn_with_token_endpoint(handler).expect("mock IdP");
    let plugin = plugin_on(&server, |config| {
        config.claim_mapper.token_scopes = "scope".to_owned();
        config.s2s_claim_mapper.token_scopes = "s2s_scope".to_owned();
    });

    let Ok(ClientCredentialsOutcome::Issued(result)) = exchange(&plugin, plain()).await else {
        panic!("issued");
    };

    assert_eq!(
        result.security_context.token_scopes,
        ["orders:write".to_owned()]
    );
    assert_eq!(posts.load(Ordering::SeqCst), 1);
}

/// A token endpoint whose JWT grants `orders:read` and whose OAuth response carries
/// `response_scope` as its top-level `scope` (omitted for `None`), counting its POSTs.
fn endpoint_with_response_scope(
    response_scope: Option<&'static str>,
) -> (
    Arc<AtomicUsize>,
    impl Fn(&HttpMockRequest, &str) -> HttpMockResponse + Send + Sync + 'static,
) {
    let posts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&posts);
    let handler = move |req: &HttpMockRequest, issuer: &str| {
        let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
        let params = common::form_params(req);
        let claims = json!({
            "sub": "550e8400-e29b-41d4-a716-446655440333",
            "iss": issuer,
            "exp": common::future_exp(),
            "client_id": params.get("client_id").cloned().unwrap_or_default(),
            "tenant_id": "550e8400-e29b-41d4-a716-446655440222",
            "scope": "orders:read",
            "jti": format!("token-{n}"),
        });
        let mut body = json!({
            "access_token": common::sign_jwt(&claims, Some(common::TEST_KID)),
            "token_type": "Bearer",
            "expires_in": 300,
        });
        if let Some(scope) = response_scope {
            body["scope"] = json!(scope);
        }
        common::json_response(200, &body)
    };
    (posts, handler)
}

/// The scopes granted by an exchange and by authenticating the token it issued.
async fn granted_scopes(
    first_party: bool,
    requested: Option<&[&str]>,
    response_scope: Option<&'static str>,
) -> (Vec<String>, Vec<String>) {
    let (posts, handler) = endpoint_with_response_scope(response_scope);
    let server = common::MockOidcServer::spawn_with_token_endpoint(handler).expect("mock IdP");
    let plugin = plugin_on(&server, |config| {
        if first_party {
            config.claim_mapper_options.first_party_clients = vec!["svc".to_owned()];
        }
    });
    let request = plain().with_scopes(
        requested.map(|scopes| authn_resolver_sdk::ScopeSet::new(scopes).expect("scopes")),
    );

    let Ok(ClientCredentialsOutcome::Issued(issued)) = exchange(&plugin, request).await else {
        panic!("issued");
    };
    let token = issued
        .access_token
        .as_ref()
        .expect("an issued token")
        .expose_secret()
        .to_owned();
    let Ok(AuthenticationOutcome::Authenticated(authenticated)) =
        AuthNResolverPluginBackend::authenticate(
            &*plugin,
            PlatformSecurityContext::outbound_marker(),
            AuthenticationRequest::new(token),
        )
        .await
    else {
        panic!("the issued token authenticates");
    };

    assert_eq!(posts.load(Ordering::SeqCst), 1);
    (
        issued.security_context.token_scopes,
        authenticated.security_context.token_scopes,
    )
}

/// The OAuth response's top-level `scope` never sets the granted scopes: a conflicting one is
/// ignored, and the exchange grants what authenticating the issued token grants — the signed
/// claims for a third-party client, everything for a first-party one, with or without
/// requested scopes.
#[tokio::test(flavor = "multi_thread")]
async fn a_conflicting_response_scope_grants_nothing() {
    for response_scope in [None, Some("admin:all")] {
        for requested in [None, Some(&["orders:read"][..])] {
            let (exchanged, authenticated) = granted_scopes(false, requested, response_scope).await;
            assert_eq!(exchanged, ["orders:read".to_owned()], "third party");
            assert_eq!(authenticated, exchanged, "third party");

            let (exchanged, authenticated) = granted_scopes(true, requested, response_scope).await;
            assert_eq!(exchanged, ["*".to_owned()], "first party");
            assert_eq!(authenticated, exchanged, "first party");
        }
    }
}
