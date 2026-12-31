#![cfg(feature = "rest-client")]
#![allow(clippy::expect_used)]
//! Both REST clients must turn a `200` with a nil subject or tenant into
//! `Internal` for either operation (authn-resolver DESIGN §3.1, §3.3).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use authn_resolver_sdk::{
    AuthNClientOptions, AuthNResolverApi, AuthNResolverApiRestClient,
    AuthNResolverApiRestResolvingClient, AuthenticationRequest, ClientCredentialsRequest,
};
use axum::Json;
use axum::routing::post;
use serde_json::{Value, json};
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_contract::runtime::resolving::{EndpointResolver, ResolveError};
use toolkit_contract::wiring::ClientTuning;
use toolkit_security::PlatformSecurityContext;

const NIL: &str = "00000000-0000-0000-0000-000000000000";
const SOME: &str = "550e8400-e29b-41d4-a716-446655440001";

/// An identity with the given subject and tenant ids.
fn identity(subject: &str, tenant: &str) -> Value {
    json!({ "subject_id": subject, "subject_tenant_id": tenant, "token_scopes": [] })
}

/// A peer answering both routes `200` with `identity`, counting its calls.
async fn peer(identity: Value) -> (String, Arc<AtomicUsize>) {
    peer_with_token(identity, None).await
}

async fn peer_with_token(identity: Value, token: Option<&str>) -> (String, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let (mut authenticated, issued) = (
        json!({
            "outcome": "authenticated",
            "security_context": identity.clone(),
            "cache": { "mode": "max-age", "max_age_ms": 60_000 },
        }),
        json!({
            "outcome": "issued",
            "security_context": identity,
            "cache": { "mode": "max-age", "max_age_ms": 60_000 },
            "access_token": "issued-token",
        }),
    );
    if let Some(token) = token {
        authenticated["access_token"] = json!(token);
    }
    let (a, b) = (Arc::clone(&calls), Arc::clone(&calls));
    let app = axum::Router::new()
        .route(
            "/authn-resolver/v1/authenticate",
            post(move || {
                a.fetch_add(1, Ordering::SeqCst);
                let body = authenticated.clone();
                async move { Json(body) }
            }),
        )
        .route(
            "/authn-resolver/v1/exchange-client-credentials",
            post(move || {
                b.fetch_add(1, Ordering::SeqCst);
                let body = issued.clone();
                async move { Json(body) }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    (format!("http://{addr}"), calls)
}

/// A directory with one fixed endpoint.
struct Fixed(String);

#[async_trait]
impl EndpointResolver for Fixed {
    async fn resolve_endpoint(&self, _gear: &str) -> Result<Option<String>, ResolveError> {
        Ok(Some(self.0.clone()))
    }
}

struct StalledDirectory;

#[async_trait]
impl EndpointResolver for StalledDirectory {
    async fn resolve_endpoint(&self, _gear: &str) -> Result<Option<String>, ResolveError> {
        std::future::pending().await
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_discovery_ends_at_the_transport_timeout() {
    use std::time::Duration;

    for timeout in [None, Some(Duration::from_secs(45))] {
        let tuning = ClientTuning {
            timeout,
            ..ClientTuning::default()
        };
        let http_timeout = tuning.apply_to("https://resolver.test").timeout;
        let client = AuthNResolverApiRestResolvingClient::new(
            Arc::new(StalledDirectory),
            "authn-resolver",
            tuning,
        );
        let start = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            http_timeout + Duration::from_secs(10),
            client.authenticate(marker(), AuthenticationRequest::new("presented")),
        )
        .await
        .expect("discovery is bounded");
        assert!(matches!(
            result,
            Err(CanonicalError::ServiceUnavailable { .. })
        ));
        assert_eq!(start.elapsed(), http_timeout);
    }
}

/// A reachable peer that never sends headers must hit the HTTP deadline
/// before the default acquisition budget runs out.
#[tokio::test]
async fn a_silent_peer_hits_the_default_http_deadline() {
    use std::time::Duration;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let endpoint = format!("http://{}", listener.local_addr().expect("addr"));
    let client = AuthNResolverApiRestResolvingClient::new(
        Arc::new(Fixed(endpoint)),
        "authn-resolver",
        ClientTuning {
            require_tls: Some(false),
            ..ClientTuning::default()
        },
    );
    let call = tokio::spawn(async move {
        client
            .authenticate(marker(), AuthenticationRequest::new("presented"))
            .await
    });
    // Let real I/O establish the connection before advancing virtual time.
    let (_socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .expect("client connected")
        .expect("accept");
    tokio::time::pause();
    let result = tokio::time::timeout(Duration::from_secs(36), call)
        .await
        .expect("bounded request")
        .expect("client task");
    assert!(matches!(
        result,
        Err(CanonicalError::DeadlineExceeded { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn discovery_is_bounded_even_when_inbound_caching_is_disabled() {
    use std::time::Duration;
    let mut options = AuthNClientOptions::default();
    options.cache.inbound.max_ttl = Duration::ZERO;
    options.cache.inbound.acquisition_timeout = Duration::from_secs(2);
    let client = AuthNResolverApiRestResolvingClient::with_options(
        Arc::new(StalledDirectory),
        "authn-resolver",
        ClientTuning::default(),
        &options,
    )
    .expect("client");
    let start = tokio::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        client.authenticate(marker(), AuthenticationRequest::new("presented")),
    )
    .await
    .expect("acquisition timeout must cover discovery");
    assert!(matches!(
        result,
        Err(CanonicalError::ServiceUnavailable { .. })
    ));
    assert_eq!(start.elapsed(), options.cache.inbound.acquisition_timeout);
}

/// Both public clients on `endpoint`.
fn clients(endpoint: &str) -> Vec<(&'static str, Arc<dyn AuthNResolverApi>)> {
    vec![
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

fn marker() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

#[tokio::test]
async fn neither_client_accepts_or_caches_an_empty_exchanged_bearer() {
    let (endpoint, calls) = peer_with_token(identity(SOME, SOME), Some("")).await;
    for (name, client) in clients(&endpoint) {
        for _ in 0..2 {
            let result = client
                .authenticate(marker(), AuthenticationRequest::new("presented"))
                .await;
            assert!(
                matches!(result, Err(CanonicalError::Internal { .. })),
                "{name}"
            );
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn a_success_with_a_nil_identity_is_an_internal_failure() {
    for (subject, tenant) in [(NIL, SOME), (SOME, NIL)] {
        let (endpoint, calls) = peer(identity(subject, tenant)).await;
        for (name, client) in clients(&endpoint) {
            for round in 0..2 {
                let authenticated = client
                    .authenticate(marker(), AuthenticationRequest::new("presented"))
                    .await;
                assert!(
                    matches!(authenticated, Err(CanonicalError::Internal { .. })),
                    "{name} authenticate: {authenticated:?}"
                );

                let issued = client
                    .exchange_client_credentials(
                        marker(),
                        ClientCredentialsRequest::new("svc", "secret"),
                    )
                    .await;
                // The resolving client's S2S cache backs off after the
                // failure: the repeat fails without reaching the peer.
                let backed_off = name == "resolving" && round == 1;
                assert!(
                    if backed_off {
                        matches!(issued, Err(CanonicalError::ServiceUnavailable { .. }))
                    } else {
                        matches!(issued, Err(CanonicalError::Internal { .. }))
                    },
                    "{name} exchange round {round}: success = {}",
                    issued.is_ok()
                );
            }
        }
        // Nothing was stored: every authenticate reached the peer (2 clients
        // x 2 rounds), and every exchange but the backed-off one (3).
        assert_eq!(calls.load(Ordering::SeqCst), 7);
    }
}

/// Counts the peer's calls per client: the resolving client reuses a
/// `MaxAge` success, the fixed one never does.
#[tokio::test]
async fn only_the_resolving_client_reuses_a_success() {
    for (name, expected) in [("fixed", 4), ("resolving", 2)] {
        let (endpoint, calls) = peer(identity(SOME, SOME)).await;
        let client = clients(&endpoint)
            .into_iter()
            .find_map(|(n, client)| (n == name).then_some(client))
            .expect("client");
        for _ in 0..2 {
            let authenticated = client
                .authenticate(marker(), AuthenticationRequest::new("presented"))
                .await;
            assert!(authenticated.is_ok(), "{name} authenticate failed");
            let issued = client
                .exchange_client_credentials(
                    marker(),
                    ClientCredentialsRequest::new("svc", "secret"),
                )
                .await;
            assert!(issued.is_ok(), "{name} exchange failed");
        }
        assert_eq!(calls.load(Ordering::SeqCst), expected, "{name}");
    }
}

#[tokio::test]
async fn fixed_client_requires_https_by_default() {
    let http = ClientConfig::new("http://127.0.0.1:8080");
    for cfg in [http.clone(), http.clone().with_require_tls(true)] {
        assert!(matches!(
            AuthNResolverApiRestClient::new(cfg),
            Err(toolkit_http::HttpError::InvalidScheme { .. })
        ));
    }
    assert!(AuthNResolverApiRestClient::new(http.with_require_tls(false)).is_ok());
    assert!(AuthNResolverApiRestClient::new(ClientConfig::new("https://resolver.test")).is_ok());
}

/// The start-up check that `#[toolkit::consumes]` runs on a static endpoint
/// refuses exactly what the client refuses when it is built.
#[tokio::test]
async fn the_start_up_check_decides_as_the_client() {
    use toolkit::discovery::{StaticEndpointResolver, check_static_rest_endpoint};
    use toolkit_contract::runtime::tls::{BetweenProcesses, ClientTlsContext};

    for mode in [
        BetweenProcesses::None,
        BetweenProcesses::Native,
        BetweenProcesses::Mesh,
    ] {
        let context = ClientTlsContext::new(mode, std::collections::BTreeMap::new(), None)
            .expect("no default bundle");
        for (require_tls, require_tls_inherited) in [
            (None, false),
            (Some(true), false),
            (Some(false), true),
            (Some(false), false),
        ] {
            let tuning = ClientTuning {
                require_tls,
                require_tls_inherited,
                ..ClientTuning::default()
            }
            .with_client_tls(Some(context.clone()));
            for endpoint in [
                "http://127.0.0.1:8080",
                "http://resolver.test:8080",
                "https://127.0.0.1:8443",
                "https://resolver.test:8443",
            ] {
                let case = format!(
                    "{mode:?}, require_tls {require_tls:?}, inherited \
                     {require_tls_inherited}, {endpoint}"
                );
                let checked = check_static_rest_endpoint(
                    AuthNResolverApiRestResolvingClient::REQUIRES_TLS_BY_DEFAULT,
                    "api-gateway",
                    "authn-resolver",
                    &StaticEndpointResolver::new(endpoint),
                    &tuning,
                );
                let built = AuthNResolverApiRestClient::new(tuning.apply_to(endpoint));
                let refused = matches!(built, Err(toolkit_http::HttpError::InvalidScheme { .. }));
                assert_eq!(checked.is_err(), refused, "{case}: {checked:?}");
                let own_false = require_tls == Some(false) && !require_tls_inherited;
                let opted_out = own_false && mode != BetweenProcesses::Native;
                let accepted = opted_out || endpoint.starts_with("https:");
                assert_eq!(checked.is_ok(), accepted, "{case}: {checked:?}");
            }
        }
    }
}

/// A discovered `http` endpoint is refused, before any request reaches the peer,
/// unless `require_tls: false` is the dependency's own: an unset key and a
/// `false` inherited from `clients.defaults` are not an opt-out. `native`
/// allows no opt-out at all.
#[tokio::test]
async fn a_discovered_plaintext_endpoint_needs_the_dependencys_own_opt_out() {
    use toolkit_contract::runtime::tls::{BetweenProcesses, ClientTlsContext};

    for mode in [
        BetweenProcesses::None,
        BetweenProcesses::Mesh,
        BetweenProcesses::Native,
    ] {
        let context = ClientTlsContext::new(mode, std::collections::BTreeMap::new(), None)
            .expect("no default bundle");
        for (require_tls, require_tls_inherited) in
            [(None, false), (Some(false), true), (Some(false), false)]
        {
            let (endpoint, calls) = peer(identity(SOME, SOME)).await;
            let client = AuthNResolverApiRestResolvingClient::new(
                Arc::new(Fixed(endpoint)),
                "authn-resolver",
                ClientTuning {
                    require_tls,
                    require_tls_inherited,
                    ..ClientTuning::default()
                }
                .with_client_tls(Some(context.clone())),
            );
            let result = client
                .authenticate(marker(), AuthenticationRequest::new("presented"))
                .await;
            let own_false = require_tls == Some(false) && !require_tls_inherited;
            let allowed = own_false && mode != BetweenProcesses::Native;
            let case = format!("{mode:?}, {require_tls:?}, inherited {require_tls_inherited}");
            assert_eq!(result.is_ok(), allowed, "{case}: {result:?}");
            assert_eq!(calls.load(Ordering::SeqCst), usize::from(allowed), "{case}");
        }
    }
}

#[tokio::test]
async fn the_resolving_client_takes_validated_options() {
    let (endpoint, calls) = peer(identity(SOME, SOME)).await;
    let resolver = Arc::new(Fixed(endpoint));
    let options: AuthNClientOptions =
        serde_json::from_value(json!({ "cache": { "inbound": { "max_ttl": "0s" } } }))
            .expect("options");
    let client = AuthNResolverApiRestResolvingClient::with_options(
        resolver.clone(),
        "authn-resolver",
        ClientTuning {
            require_tls: Some(false),
            ..ClientTuning::default()
        },
        &options,
    )
    .expect("valid");
    for _ in 0..2 {
        let authenticated = client
            .authenticate(marker(), AuthenticationRequest::new("presented"))
            .await;
        assert!(authenticated.is_ok(), "authenticate failed");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2, "max_ttl 0: nothing reused");

    let invalid: AuthNClientOptions =
        serde_json::from_value(json!({ "cache": { "s2s": { "max_entries": 0 } } }))
            .expect("options");
    let refused = AuthNResolverApiRestResolvingClient::with_options(
        resolver,
        "authn-resolver",
        ClientTuning {
            require_tls: Some(false),
            ..ClientTuning::default()
        },
        &invalid,
    );
    assert!(refused.is_err_and(|err| err.field == "cache.s2s.max_entries"));
}

#[tokio::test]
async fn a_usable_identity_is_a_success() {
    let (endpoint, _calls) = peer(identity(SOME, SOME)).await;
    for (name, client) in clients(&endpoint) {
        let authenticated = client
            .authenticate(marker(), AuthenticationRequest::new("presented"))
            .await;
        assert!(authenticated.is_ok(), "{name}: {authenticated:?}");
        let issued = client
            .exchange_client_credentials(marker(), ClientCredentialsRequest::new("svc", "secret"))
            .await;
        assert!(issued.is_ok(), "{name} exchange failed");
    }
}

/// Both clients reject oversized or control-bearing tokens before RPC or caching.
#[tokio::test]
async fn a_token_breaking_the_bearer_rule_is_rejected_without_a_call() {
    let (endpoint, calls) = peer(identity(SOME, SOME)).await;
    let too_long = "a".repeat(authn_resolver_sdk::MAX_PRESENTED_TOKEN_BYTES + 1);
    for (name, client) in clients(&endpoint) {
        for token in [too_long.as_str(), "line\nbreak"] {
            let outcome = client
                .authenticate(marker(), AuthenticationRequest::new(token))
                .await
                .expect("a rejection, not an error");

            assert!(
                matches!(
                    &outcome,
                    authn_resolver_sdk::AuthenticationOutcome::Rejected(rejection)
                        if rejection.reason == authn_resolver_sdk::RejectionReason::Invalid
                ),
                "{name}: {}",
                token.len()
            );
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0, "no RPC was made");
}
