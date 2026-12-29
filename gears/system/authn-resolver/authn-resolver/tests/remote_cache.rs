#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! Count mock backend calls through the remote fixture to check reuse,
//! `NoStore`, `fresh` and TTL limits under controlled time. Also check
//! sanitised Problems and transport deadlines.

mod remote_fixture;

use std::sync::Arc;
use std::time::Duration;

use authn_resolver_sdk::cache::CacheTime;
use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{
    AuthNClientOptions, AuthNResolverPluginBackend, AuthenticationOutcome, AuthenticationRequest,
    AuthenticationResult, CachePolicy, ClientCredentialsRequest, Rejection, RejectionReason,
    WireSecurityContext,
};
use remote_fixture::{Backend, Delayed, Directory, Resolver};
use serde_json::json;
use toolkit_canonical_errors::CanonicalError;
use uuid::Uuid;

fn identity() -> WireSecurityContext {
    WireSecurityContext::new(Uuid::from_u128(31), Uuid::from_u128(32), Vec::new())
}

fn authenticated(cache: CachePolicy) -> AuthenticationOutcome {
    AuthenticationOutcome::Authenticated(AuthenticationResult::new(identity(), cache))
}

/// A dedicated resolver over `mock`, registered in a fresh directory. The resolver does not
/// cache, so each backend call is one network call it served.
async fn served(mock: &Arc<MockAuthNResolver>) -> (Resolver, Arc<Directory>) {
    let directory = Arc::new(Directory::default());
    let backend = Arc::clone(mock) as Arc<dyn AuthNResolverPluginBackend>;
    let resolver = remote_fixture::dedicated(Backend::Double(backend), &directory).await;
    (resolver, directory)
}

async fn authenticate(api: &Arc<dyn authn_resolver_sdk::AuthNResolverApi>, token: &str) -> bool {
    matches!(
        api.authenticate(remote_fixture::marker(), AuthenticationRequest::new(token))
            .await,
        Ok(AuthenticationOutcome::Authenticated(_))
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_authentications_of_one_token_are_one_network_call() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(authenticated(CachePolicy::MaxAge(Duration::from_secs(
        60,
    )))));
    let (_resolver, directory) = served(&mock).await;
    let consumer = remote_fixture::consumer(&directory).await;

    assert!(authenticate(&consumer.api, "reused").await);
    assert!(authenticate(&consumer.api, "reused").await);

    assert_eq!(mock.authenticate_call_count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_can_allow_rejection_reuse_over_rest() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(AuthenticationOutcome::Rejected(
        Rejection::new(RejectionReason::Expired)
            .with_cache(CachePolicy::MaxAge(Duration::from_secs(60))),
    )));
    let (_resolver, directory) = served(&mock).await;
    let time = CacheTime::new();
    let options =
        serde_json::from_value(json!({"cache":{"inbound":{"negative":{"max_ttl":"5s"}}}})).unwrap();
    let api = remote_fixture::resolving_at(&directory, &options, &time);
    for left in [5, 4] {
        let outcome = api
            .authenticate(
                remote_fixture::marker(),
                AuthenticationRequest::new("expired"),
            )
            .await;
        assert!(matches!(outcome, Ok(AuthenticationOutcome::Rejected(r))
            if r.reason == RejectionReason::Expired && r.cache == CachePolicy::MaxAge(Duration::from_secs(left))));
        time.advance(Duration::from_secs(1));
    }
    assert_eq!(mock.authenticate_call_count(), 1);
    time.advance(Duration::from_secs(3));
    mock.authenticate_returns(Ok(authenticated(CachePolicy::NoStore)));
    assert!(authenticate(&api, "expired").await);
    assert_eq!(mock.authenticate_call_count(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_store_reaches_the_resolver_every_time() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(authenticated(CachePolicy::NoStore)));
    let (_resolver, directory) = served(&mock).await;
    let consumer = remote_fixture::consumer(&directory).await;

    assert!(authenticate(&consumer.api, "not-reused").await);
    assert!(authenticate(&consumer.api, "not-reused").await);

    assert_eq!(mock.authenticate_call_count(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fresh_reaches_the_plugin() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.exchange_returns(Ok(MockAuthNResolver::issued(identity(), "issued-token")));
    let (_resolver, directory) = served(&mock).await;
    let consumer = remote_fixture::consumer(&directory).await;

    let issued = consumer
        .api
        .exchange_client_credentials(
            remote_fixture::marker(),
            ClientCredentialsRequest::new("svc", "secret").with_fresh(true),
        )
        .await;

    assert!(issued.is_ok());
    let calls = mock.exchange_calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].fresh, "the plugin saw fresh = true");
}

/// The defaults reuse a 60s verdict; a 1s `max_ttl` ends reuse after 1s. Each client is
/// observed on its own, on controlled time (no sleep).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_defaults_and_a_given_ceiling_bound_reuse() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(authenticated(CachePolicy::MaxAge(Duration::from_secs(
        60,
    )))));
    let (_resolver, directory) = served(&mock).await;
    let time = CacheTime::new();
    let defaults = remote_fixture::resolving_at(&directory, &AuthNClientOptions::default(), &time);
    let options: AuthNClientOptions =
        serde_json::from_value(json!({ "cache": { "inbound": { "max_ttl": "1s" } } }))
            .expect("options");
    let bounded = remote_fixture::resolving_at(&directory, &options, &time);

    assert!(authenticate(&defaults, "bounded").await);
    assert_eq!(mock.authenticate_call_count(), 1, "the defaults load");
    assert!(authenticate(&bounded, "bounded").await);
    assert_eq!(
        mock.authenticate_call_count(),
        2,
        "the bounded client loads"
    );

    time.advance(Duration::from_millis(1200));
    assert!(authenticate(&defaults, "bounded").await);
    assert_eq!(
        mock.authenticate_call_count(),
        2,
        "the defaults still reuse"
    );
    assert!(authenticate(&bounded, "bounded").await);
    assert_eq!(
        mock.authenticate_call_count(),
        3,
        "the 1s ceiling ended reuse"
    );
}

/// `new` (the constructor `consumes` uses) builds a caching client.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_builds_a_caching_client() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(authenticated(CachePolicy::MaxAge(Duration::from_secs(
        60,
    )))));
    let (_resolver, directory) = served(&mock).await;
    let client = remote_fixture::resolving(&directory, None);

    assert!(authenticate(&client, "reused").await);
    assert!(authenticate(&client, "reused").await);
    assert_eq!(mock.authenticate_call_count(), 1);
}

/// `fresh` bypasses a warm inbound verdict and reaches the plugin, which answers anew.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fresh_bypasses_a_warm_inbound_verdict() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(authenticated(CachePolicy::MaxAge(Duration::from_secs(
        60,
    )))));
    let (_resolver, directory) = served(&mock).await;
    let client = remote_fixture::resolving(&directory, None);
    assert!(authenticate(&client, "warm").await);

    let changed = WireSecurityContext::new(Uuid::from_u128(41), Uuid::from_u128(32), Vec::new());
    mock.authenticate_returns(Ok(AuthenticationOutcome::Authenticated(
        AuthenticationResult::new(changed, CachePolicy::MaxAge(Duration::from_secs(60))),
    )));
    let fresh = client
        .authenticate(
            remote_fixture::marker(),
            AuthenticationRequest::new("warm").with_fresh(true),
        )
        .await;
    assert!(
        matches!(&fresh, Ok(AuthenticationOutcome::Authenticated(result))
            if result.security_context.subject_id == Uuid::from_u128(41)),
        "the plugin's new verdict"
    );
    let calls = mock.authenticate_calls();
    assert_eq!(calls.len(), 2, "fresh reached the resolver");
    assert!(calls[1].fresh, "the plugin saw fresh = true");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resolver_slower_than_the_transport_deadline_is_deadline_exceeded() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(authenticated(CachePolicy::NoStore)));
    let slow = Arc::new(Delayed {
        delay: Duration::from_secs(2),
        inner: Arc::clone(&mock) as Arc<dyn AuthNResolverPluginBackend>,
    });
    let directory = Arc::new(Directory::default());
    let _resolver = remote_fixture::dedicated(Backend::Double(slow), &directory).await;
    let client = remote_fixture::resolving_with_timeout(&directory, Duration::from_millis(200));

    let outcome = client
        .authenticate(remote_fixture::marker(), AuthenticationRequest::new("slow"))
        .await;

    assert!(
        matches!(outcome, Err(CanonicalError::DeadlineExceeded { .. })),
        "{outcome:?}"
    );
}
