#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! The remote `AuthN` role through the directory-resolved fixture (Task 3 step 9), on the
//! production `OoP` host. An embedded (`rest.enabled: false`) and a dedicated resolver boot
//! against one recording directory: only the dedicated one registers itself, only it receives
//! the consumer's calls, and the embedded one serves no `AuthN` route.

mod remote_fixture;

use std::sync::Arc;

use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{
    AuthNResolverPluginBackend, AuthenticationOutcome, AuthenticationRequest, AuthenticationResult,
    CachePolicy, ClientCredentialsOutcome, ClientCredentialsRequest, WireSecurityContext,
};
use remote_fixture::{Backend, Credentials, Directory, INTERNAL_TOKEN};
use serde_json::json;
use uuid::Uuid;

const AUTHENTICATE: &str = "/authn-resolver/v1/authenticate";

fn backend() -> Arc<MockAuthNResolver> {
    let identity = WireSecurityContext::new(Uuid::from_u128(41), Uuid::from_u128(42), Vec::new());
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(AuthenticationOutcome::Authenticated(
        AuthenticationResult::new(identity.clone(), CachePolicy::NoStore)
            .with_access_token("role-exchanged-token"),
    )));
    mock.exchange_returns(Ok(MockAuthNResolver::issued(identity, "role-issued-token")));
    mock
}

fn double(mock: &Arc<MockAuthNResolver>) -> Backend {
    Backend::Double(Arc::clone(mock) as Arc<dyn AuthNResolverPluginBackend>)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_dedicated_resolver_is_registered_and_reached() {
    let directory = Arc::new(Directory::default());
    let (embedded_backend, dedicated_backend) = (backend(), backend());
    let embedded = remote_fixture::embedded(double(&embedded_backend), &directory).await;
    let dedicated = remote_fixture::dedicated(double(&dedicated_backend), &directory).await;

    assert_eq!(
        directory.listed(),
        vec![dedicated.base_url.clone()],
        "exactly the dedicated endpoint is registered"
    );
    let consumer = remote_fixture::consumer(&directory).await;
    let authenticated = consumer
        .api
        .authenticate(
            remote_fixture::marker(),
            AuthenticationRequest::new("role-token"),
        )
        .await;
    let carried = matches!(
        &authenticated,
        Ok(AuthenticationOutcome::Authenticated(result))
            if result.access_token.as_ref().map(authn_resolver_sdk::WireSecret::expose_secret)
                == Some("role-exchanged-token")
    );
    assert!(
        carried,
        "authenticate carries the backend's access token over REST"
    );
    let issued = consumer
        .api
        .exchange_client_credentials(
            remote_fixture::marker(),
            ClientCredentialsRequest::new("svc", "secret"),
        )
        .await;
    assert!(matches!(issued, Ok(ClientCredentialsOutcome::Issued(_))));

    // The resolver does not cache: one backend call is one request it served.
    assert_eq!(dedicated_backend.authenticate_call_count(), 1);
    assert_eq!(dedicated_backend.exchange_call_count(), 1);

    let probe = remote_fixture::post(
        &embedded.base_url,
        AUTHENTICATE,
        Credentials::Token(INTERNAL_TOKEN),
        &json!({ "bearer_token": "role-token" }),
    )
    .await;
    assert_ne!(probe.status, 200, "the embedded host serves no AuthN call");
    let openapi = remote_fixture::get(&embedded.base_url, "/openapi.json").await;
    assert!(
        openapi.body.is_some() && !openapi.mentions("/authn-resolver/v1"),
        "the embedded host documents no AuthN route"
    );
    assert_eq!(
        embedded_backend.authenticate_call_count(),
        0,
        "never reached"
    );
    assert_eq!(embedded_backend.exchange_call_count(), 0, "never reached");
}

/// The real static plugin behind the production listener: its fixture vendor, manifest and
/// credentials configuration answer both operations end to end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_static_plugin_answers_both_operations_remotely() {
    let directory = Arc::new(Directory::default());
    let _resolver = remote_fixture::dedicated(Backend::Static, &directory).await;
    let consumer = remote_fixture::consumer(&directory).await;

    let user = consumer
        .api
        .authenticate(
            remote_fixture::marker(),
            AuthenticationRequest::new(remote_fixture::STATIC_USER_TOKEN),
        )
        .await;
    assert!(
        matches!(user, Ok(AuthenticationOutcome::Authenticated(_))),
        "the configured user token is authenticated"
    );
    let unknown = consumer
        .api
        .authenticate(
            remote_fixture::marker(),
            AuthenticationRequest::new("unknown-token"),
        )
        .await;
    assert!(
        matches!(unknown, Ok(AuthenticationOutcome::Rejected(_))),
        "an unknown token is a rejection, not an error"
    );

    let issued = consumer
        .api
        .exchange_client_credentials(
            remote_fixture::marker(),
            ClientCredentialsRequest::new(
                remote_fixture::STATIC_CLIENT_ID,
                remote_fixture::STATIC_CLIENT_SECRET,
            ),
        )
        .await;
    let bearer_matches = matches!(
        &issued,
        Ok(ClientCredentialsOutcome::Issued(result))
            if result.access_token.as_ref().map(authn_resolver_sdk::WireSecret::expose_secret)
                == Some(remote_fixture::STATIC_S2S_TOKEN)
    );
    assert!(
        bearer_matches,
        "the configured credentials issue the configured token"
    );
    let refused = consumer
        .api
        .exchange_client_credentials(
            remote_fixture::marker(),
            ClientCredentialsRequest::new(remote_fixture::STATIC_CLIENT_ID, "wrong-secret"),
        )
        .await;
    assert!(
        matches!(refused, Ok(ClientCredentialsOutcome::Rejected(_))),
        "a wrong secret is a rejection"
    );
}
