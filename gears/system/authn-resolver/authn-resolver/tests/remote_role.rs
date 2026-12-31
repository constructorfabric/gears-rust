#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! Boot two resolvers on production `OoP` hosts with one recording directory.
//! Only the resolver with `rest.enabled: true` advertises, serves `AuthN`
//! routes and receives remote consumer calls.

mod remote_fixture;

use std::sync::{Arc, Mutex};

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

/// Readiness and registration cover the endpoint. A vendor mismatch must
/// fail both operations without delegating to a plugin of another vendor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_advertised_resolver_without_a_matching_plugin_fails_closed_on_first_use() {
    let directory = Arc::new(Directory::default());
    let plugin = backend();
    let resolver =
        remote_fixture::dedicated_for_vendor(double(&plugin), &directory, "missing-vendor").await;
    for (path, body) in [
        (AUTHENTICATE, json!({"bearer_token": "presented"})),
        (
            "/authn-resolver/v1/exchange-client-credentials",
            json!({"client_id": "svc", "client_secret": "secret"}),
        ),
    ] {
        let reply = remote_fixture::post(
            &resolver.base_url,
            path,
            Credentials::Token(INTERNAL_TOKEN),
            &body,
        )
        .await;
        assert!(reply.is_problem(503), "{path} returned {}", reply.status);
        assert!(!reply.mentions("missing-vendor"));
    }
    plugin.assert_authenticate_not_called();
    plugin.assert_exchange_not_called();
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
            if result.access_token.expose_secret() == remote_fixture::STATIC_S2S_TOKEN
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

/// Every event of this process from the first call on, as text. Global, since the hosts run on
/// several threads.
fn captured_events() -> impl Fn() -> String {
    static LOG: Mutex<Vec<u8>> = Mutex::new(Vec::new());

    struct Writer;
    impl std::io::Write for Writer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            LOG.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(|| Writer)
        .finish();
    tracing::subscriber::set_global_default(subscriber).expect("the only global subscriber");
    || String::from_utf8_lossy(&LOG.lock().unwrap()).into_owned()
}

/// A static plaintext endpoint stops start-up in every mode unless `require_tls: false` is
/// set in the entry of this dependency; `clients.defaults` is no opt-out. It would count as
/// resolved, so the host would report ready while the client refuses every call. Neither the
/// error nor any event shows the credentials in the endpoint.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plaintext_static_endpoint_stops_the_consumer_host() {
    use toolkit_contract::runtime::tls::{BetweenProcesses, ClientTlsContext};

    let directory = Arc::new(Directory::default());
    let events = captured_events();
    let unset = json!({ "consumes": { "authn-resolver": {
        "endpoint": "http://user:s3cret@127.0.0.1:9095/s3cret?token=s3cret"
    } } });
    let mut inherited = unset.clone();
    inherited["defaults"] = json!({ "require_tls": false });
    for (mode, clients) in [
        (BetweenProcesses::None, &unset),
        (BetweenProcesses::Native, &unset),
        (BetweenProcesses::Mesh, &unset),
        (BetweenProcesses::None, &inherited),
        (BetweenProcesses::Mesh, &inherited),
    ] {
        let tls = ClientTlsContext::new(mode, std::collections::BTreeMap::new(), None).unwrap();
        let (runtime, hub, _cancel) = remote_fixture::consumer_host(&directory, clients);
        let refused = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            runtime.with_client_tls(Some(tls)).run_gear_phases(),
        )
        .await
        .expect("start-up ends");
        let message = format!("{:#}", refused.expect_err("start-up is refused"));
        assert!(
            message.contains(
                "gears.consumes-fixture.clients.consumes.authn-resolver.endpoint: \
                 this client requires TLS by default"
            ),
            "{mode:?}: {message}"
        );
        assert!(!message.contains("s3cret"), "{mode:?}: {message}");
        assert!(
            !hub.for_gear("consumes-fixture")
                .has_remote_proxy::<dyn authn_resolver_sdk::AuthNResolverApi>(),
            "{mode:?}: no client is wired"
        );
    }
    let events = events();
    assert!(
        events.contains("STATIC endpoint override in use") && events.contains("127.0.0.1:9095"),
        "the override warning is captured: {events}"
    );
    assert!(!events.contains("s3cret"), "{events}");
}

/// The opt-out in the dependency's own entry: start-up wires the client to a plaintext endpoint
/// under `none` and `mesh`, whatever `clients.defaults` says; `native` refuses the setting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_dependencys_own_opt_out_allows_a_plaintext_static_endpoint() {
    use toolkit_contract::runtime::tls::{BetweenProcesses, ClientTlsContext};

    let directory = Arc::new(Directory::default());
    let clients = json!({
        "defaults": { "require_tls": true },
        "consumes": { "authn-resolver": {
            "endpoint": "http://127.0.0.1:9095",
            "require_tls": false
        } }
    });
    let boot = |mode| {
        let tls = ClientTlsContext::new(mode, std::collections::BTreeMap::new(), None).unwrap();
        let (runtime, hub, cancel) = remote_fixture::consumer_host(&directory, &clients);
        (runtime.with_client_tls(Some(tls)), hub, cancel)
    };

    let (runtime, _hub, _cancel) = boot(BetweenProcesses::Native);
    let refused = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        runtime.run_gear_phases(),
    )
    .await
    .expect("start-up ends");
    assert!(refused.is_err(), "native allows no opt-out");

    for mode in [BetweenProcesses::None, BetweenProcesses::Mesh] {
        let (runtime, hub, cancel) = boot(mode);
        let host = tokio::spawn(runtime.run_gear_phases());
        let hub = hub.for_gear("consumes-fixture");
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !hub.has_remote_proxy::<dyn authn_resolver_sdk::AuthNResolverApi>() {
                assert!(!host.is_finished(), "{mode:?}: start-up is not refused");
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the client is wired");
        cancel.cancel();
    }
}
