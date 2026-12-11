#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! Failures of the remote hop through the fixture: an unreachable
//! resolver, a resolver slower than the transport deadline (the direct result, the
//! bearer adapter and the S2S fallback), an S2S load past `acquisition_timeout`, a
//! plugin-side timeout, calls per hop, and `require_tls` against a plaintext endpoint.

mod remote_fixture;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use authn_resolver_sdk::cache::CacheTime;
use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{
    AuthNClientOptions, AuthNResolverApi, AuthNResolverBearerAuthenticator,
    AuthNResolverPluginBackend, AuthenticationOutcome, AuthenticationRequest, AuthenticationResult,
    CachePolicy, ClientCredentialsOutcome, ClientCredentialsRequest, ClientCredentialsResult,
    WireSecurityContext,
};
use remote_fixture::idp::{CLIENT_ID, CLIENT_SECRET, MockIdp};
use remote_fixture::{Backend, Counting, Directory};
use serde_json::json;
use time::UtcDateTime;
use tokio::io::AsyncReadExt;
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::wiring::ClientTuning;
use toolkit_security::{AuthNError, BearerAuthenticator, PlatformSecurityContext};
use uuid::Uuid;

#[toolkit_canonical_errors::resource_error(toolkit_gts::gts_id!("cf.test.authn.remote_suite.v1~"))]
struct TestBackend;

const ISSUED: &str = "remote-suite-issued-token";

fn identity() -> WireSecurityContext {
    WireSecurityContext::new(Uuid::from_u128(41), Uuid::from_u128(42), Vec::new())
}

/// A backend that authenticates every bearer and issues [`ISSUED`] for five minutes.
fn answering() -> Arc<MockAuthNResolver> {
    answering_for(Duration::from_secs(300))
}

/// As [`answering`], issuing for `lifetime`.
fn answering_for(lifetime: Duration) -> Arc<MockAuthNResolver> {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(AuthenticationOutcome::Authenticated(
        AuthenticationResult::new(identity(), CachePolicy::NoStore),
    )));
    let expires_at = UtcDateTime::now() + lifetime;
    mock.exchange_returns(Ok(ClientCredentialsOutcome::Issued(
        ClientCredentialsResult::new(
            identity().with_expires_at(expires_at),
            CachePolicy::MaxAge(lifetime),
        )
        .with_access_token(ISSUED),
    )));
    mock
}

/// A backend that answers like `inner`, after `delay` once switched to slow.
struct Switchable {
    slow: AtomicBool,
    delay: Duration,
    inner: Arc<dyn AuthNResolverPluginBackend>,
}

impl Switchable {
    async fn pace(&self) {
        if self.slow.load(Ordering::SeqCst) {
            tokio::time::sleep(self.delay).await;
        }
    }
}

#[async_trait]
impl AuthNResolverPluginBackend for Switchable {
    async fn authenticate(
        &self,
        ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        self.pace().await;
        self.inner.authenticate(ctx, req).await
    }

    async fn exchange_client_credentials(
        &self,
        ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        self.pace().await;
        self.inner.exchange_client_credentials(ctx, req).await
    }
}

fn request() -> ClientCredentialsRequest {
    ClientCredentialsRequest::new("svc", "svc-secret")
}

fn issued(outcome: &Result<ClientCredentialsOutcome, CanonicalError>) -> bool {
    matches!(
        outcome,
        Ok(ClientCredentialsOutcome::Issued(result))
            if result.access_token.as_ref().is_some_and(|t| t.expose_secret() == ISSUED)
    )
}

fn unavailable<T>(outcome: &Result<T, CanonicalError>) -> bool {
    matches!(outcome, Err(CanonicalError::ServiceUnavailable { .. }))
}

fn deadline_exceeded<T>(outcome: &Result<T, CanonicalError>) -> bool {
    matches!(outcome, Err(CanonicalError::DeadlineExceeded { .. }))
}

async fn authenticate(
    api: &Arc<dyn AuthNResolverApi>,
) -> Result<AuthenticationOutcome, CanonicalError> {
    api.authenticate(
        remote_fixture::marker(),
        AuthenticationRequest::new("bearer"),
    )
    .await
}

async fn exchange(
    api: &Arc<dyn AuthNResolverApi>,
    request: ClientCredentialsRequest,
) -> Result<ClientCredentialsOutcome, CanonicalError> {
    api.exchange_client_credentials(remote_fixture::marker(), request)
        .await
}

async fn adapter_is_unavailable(api: &Arc<dyn AuthNResolverApi>) -> bool {
    let adapter = AuthNResolverBearerAuthenticator::new(Arc::clone(api));
    matches!(
        adapter.authenticate("bearer").await,
        Err(AuthNError::Unavailable)
    )
}

/// A loopback port nothing listens on.
fn closed_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_resolver_is_unavailable_on_both_operations_and_at_the_adapter() {
    let unlisted = Arc::new(Directory::default());
    let refused = Arc::new(Directory::default());
    refused.list(&format!("http://127.0.0.1:{}", closed_port()));

    for (case, directory) in [("not listed", unlisted), ("connection refused", refused)] {
        let api = remote_fixture::resolving(&directory, None);

        assert!(
            unavailable(&authenticate(&api).await),
            "{case}: authenticate"
        );
        assert!(
            unavailable(&exchange(&api, request()).await),
            "{case}: exchange"
        );
        assert!(adapter_is_unavailable(&api).await, "{case}: adapter");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resolver_slower_than_the_transport_is_deadline_exceeded_and_s2s_falls_back() {
    // The SDK cache runs on controlled time, started before the token is issued: real time
    // spent starting hosts or waiting on the network ages nothing. A ten-second token
    // without a safety margin: the background refresh point falls between 7s and 8s, the
    // entry serves until 10s.
    let time = CacheTime::new();
    let lifetime = Duration::from_secs(10);
    let backend = Arc::new(Switchable {
        slow: AtomicBool::new(false),
        delay: Duration::from_secs(2),
        inner: answering_for(lifetime),
    });
    let counting = Counting::new(Arc::clone(&backend) as Arc<dyn AuthNResolverPluginBackend>);
    let directory = Arc::new(Directory::default());
    let _resolver = remote_fixture::dedicated(
        Backend::Double(Arc::clone(&counting) as Arc<dyn AuthNResolverPluginBackend>),
        &directory,
    )
    .await;
    // The transport deadline is far below the default 30s acquisition timeout: the hop's own
    // deadline, not the cache's, ends a slow call.
    let tuning = ClientTuning {
        timeout: Some(Duration::from_millis(300)),
        ..ClientTuning::default()
    };
    let options: AuthNClientOptions =
        serde_json::from_value(json!({ "cache": { "s2s": { "safety_margin": "0s" } } })).unwrap();
    let api = remote_fixture::resolving_tuned_at(&directory, tuning, &options, &time);
    assert!(
        issued(&exchange(&api, request()).await),
        "the entry is stored"
    );
    backend.slow.store(true, Ordering::SeqCst);

    assert!(
        deadline_exceeded(&authenticate(&api).await),
        "the direct result"
    );
    assert!(adapter_is_unavailable(&api).await, "the adapter");

    // Past the refresh point an ordinary call is served the entry and starts the
    // background refresh, which meets the transport deadline.
    time.advance(Duration::from_millis(8_100));
    assert!(
        issued(&exchange(&api, request()).await),
        "the entry serves meanwhile"
    );
    counting.until_exchanges(2).await;
    // A conditional call replacing the entry's token is the barrier that the refresh
    // settled: it joins the running background load and fails with it after the 300ms
    // transport deadline, or, started after that, meets the backoff the failure began.
    // Neither reaches the resolver.
    let settled = tokio::time::timeout(
        Duration::from_secs(10),
        exchange(
            &api,
            request().replacing(&secrecy::SecretString::from(ISSUED.to_owned())),
        ),
    )
    .await
    .expect("the background refresh settles");
    assert!(
        unavailable(&settled) || deadline_exceeded(&settled),
        "the conditional call gets the outage: {:?}",
        settled.as_ref().err()
    );
    let refreshes = counting.exchanges();
    assert_eq!(refreshes, 2, "one background refresh");

    // The outage starts a backoff: an ordinary call falls back to the live entry, a forced
    // call gets the outage; neither reaches the resolver.
    assert!(
        issued(&exchange(&api, request()).await),
        "an ordinary call falls back"
    );
    assert!(
        unavailable(&exchange(&api, request().with_fresh(true)).await),
        "a forced call gets the outage"
    );
    assert_eq!(
        counting.exchanges(),
        refreshes,
        "no call during the backoff"
    );
}

/// A backend whose exchange records its entry, holds for `delay`, then records its end.
struct Hanging {
    delay: Duration,
    entered: AtomicBool,
    finished: AtomicBool,
    inner: Arc<dyn AuthNResolverPluginBackend>,
}

#[async_trait]
impl AuthNResolverPluginBackend for Hanging {
    async fn authenticate(
        &self,
        ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        self.inner.authenticate(ctx, req).await
    }

    async fn exchange_client_credentials(
        &self,
        ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        self.entered.store(true, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        self.finished.store(true, Ordering::SeqCst);
        self.inner.exchange_client_credentials(ctx, req).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_s2s_load_past_the_acquisition_timeout_is_unavailable() {
    let hanging = Arc::new(Hanging {
        delay: Duration::from_secs(5),
        entered: AtomicBool::new(false),
        finished: AtomicBool::new(false),
        inner: answering() as Arc<dyn AuthNResolverPluginBackend>,
    });
    let directory = Arc::new(Directory::default());
    let _resolver = remote_fixture::dedicated(
        Backend::Double(Arc::clone(&hanging) as Arc<dyn AuthNResolverPluginBackend>),
        &directory,
    )
    .await;
    let tuning = ClientTuning {
        timeout: Some(Duration::from_secs(30)),
        ..ClientTuning::default()
    };
    let options: AuthNClientOptions =
        serde_json::from_value(json!({ "cache": { "s2s": { "acquisition_timeout": "300ms" } } }))
            .unwrap();
    let api = remote_fixture::resolving_tuned(&directory, tuning, Some(&options));

    let started = Instant::now();
    let outcome = exchange(&api, request()).await;

    assert!(
        hanging.entered.load(Ordering::SeqCst),
        "the load reached the plugin"
    );
    assert!(
        !hanging.finished.load(Ordering::SeqCst),
        "the plugin call was still pending"
    );
    assert!(
        unavailable(&outcome),
        "a hung acquisition is ServiceUnavailable"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "bounded by the acquisition timeout, not the transport"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_side_timeout_is_unavailable_to_the_consumer() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Err(TestBackend::deadline_exceeded("plugin").create()));
    mock.exchange_returns(Err(TestBackend::deadline_exceeded("plugin").create()));
    let directory = Arc::new(Directory::default());
    let _resolver = remote_fixture::dedicated(
        Backend::Double(mock as Arc<dyn AuthNResolverPluginBackend>),
        &directory,
    )
    .await;
    let api = remote_fixture::resolving(&directory, None);

    // The resolver answers 503: the consumer's own deadline was not exceeded.
    assert!(unavailable(&authenticate(&api).await), "authenticate");
    assert!(unavailable(&exchange(&api, request()).await), "exchange");
    assert!(adapter_is_unavailable(&api).await, "adapter");
}

const AUTHENTICATE: &str = "/authn-resolver/v1/authenticate";
const EXCHANGE: &str = "/authn-resolver/v1/exchange-client-credentials";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_hop_is_called_once_per_reusable_result() {
    let idp = MockIdp::spawn(Duration::from_secs(300));
    let plugin = Counting::new(idp.plugin(Duration::from_secs(300)));
    let behind = Arc::new(Directory::default());
    let resolver = remote_fixture::dedicated(
        Backend::Double(Arc::clone(&plugin) as Arc<dyn AuthNResolverPluginBackend>),
        &behind,
    )
    .await;
    // The consumer reaches the resolver through a proxy that counts the HTTP requests.
    let proxy = remote_fixture::counting_proxy(&resolver.base_url).await;
    let directory = Arc::new(Directory::default());
    directory.list(&proxy.base_url);
    let consumer = remote_fixture::consumer(&directory).await;
    let s2s = ClientCredentialsRequest::new(CLIENT_ID, CLIENT_SECRET);
    let hops = |path| (proxy.requests(path), plugin.exchanges(), idp.posts());

    // consumer -> resolver -> plugin -> token endpoint.
    let mut bearer: Option<authn_resolver_sdk::WireSecret> = None;
    for call in 0..3 {
        let Ok(ClientCredentialsOutcome::Issued(result)) =
            exchange(&consumer.api, s2s.clone()).await
        else {
            panic!("exchange {call} was not issued");
        };
        let issued = result.access_token.expect("an issued bearer");
        match &bearer {
            None => bearer = Some(issued),
            Some(first) => assert!(
                issued.expose_secret() == first.expose_secret(),
                "exchange {call} reused the first bearer"
            ),
        }
    }
    assert_eq!(
        hops(EXCHANGE),
        (1, 1, 1),
        "three exchanges: one call at each hop"
    );

    // A fresh exchange passes every cache: one more call at each hop.
    assert!(
        matches!(
            exchange(&consumer.api, s2s.clone().with_fresh(true)).await,
            Ok(ClientCredentialsOutcome::Issued(_))
        ),
        "the fresh exchange is issued"
    );
    assert_eq!(
        hops(EXCHANGE),
        (2, 2, 2),
        "fresh: one more call at each hop"
    );

    // consumer -> resolver -> plugin; the token endpoint is not on this path.
    let bearer = bearer.expect("an issued bearer");
    for call in 0..3 {
        let outcome = consumer
            .api
            .authenticate(
                remote_fixture::marker(),
                AuthenticationRequest::new(bearer.clone()),
            )
            .await;
        assert!(
            matches!(outcome, Ok(AuthenticationOutcome::Authenticated(_))),
            "authentication {call} succeeds"
        );
    }
    assert_eq!(
        (
            proxy.requests(AUTHENTICATE),
            plugin.authentications(),
            idp.posts()
        ),
        (1, 1, 2),
        "three authentications: one resolver call, one plugin call, no POST"
    );
}

#[derive(Clone, Copy, Debug)]
enum Operation {
    Authenticate,
    Exchange,
}

/// Call `operation` through a resolving client with `require_tls` whose directory lists a
/// plaintext listener that never answers; whether the call failed and the bytes the
/// listener received.
async fn against_a_plaintext_listener(operation: Operation, require_tls: bool) -> (bool, usize) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let directory = Arc::new(Directory::default());
    directory.list(&format!("http://{}", listener.local_addr().unwrap()));
    let received = tokio::spawn(async move {
        let Ok(Ok((mut socket, _))) =
            tokio::time::timeout(Duration::from_secs(2), listener.accept()).await
        else {
            return 0;
        };
        let mut buffer = vec![0_u8; 4096];
        tokio::time::timeout(Duration::from_secs(1), socket.read(&mut buffer))
            .await
            .map_or(0, |read| read.unwrap_or(0))
    });
    let tuning = ClientTuning {
        require_tls: Some(require_tls),
        timeout: Some(Duration::from_millis(500)),
        ..ClientTuning::default()
    };
    let api = remote_fixture::resolving_tuned(&directory, tuning, None);

    let failed = match operation {
        Operation::Authenticate => authenticate(&api).await.is_err(),
        Operation::Exchange => exchange(&api, request()).await.is_err(),
    };
    (failed, received.await.unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn require_tls_refuses_a_plaintext_endpoint_before_sending_anything() {
    for operation in [Operation::Authenticate, Operation::Exchange] {
        // Control: without require_tls the same endpoint is reached.
        let (_, reached) = against_a_plaintext_listener(operation, false).await;
        assert!(
            reached > 0,
            "{operation:?}: the listed endpoint is reachable"
        );

        let (failed, received) = against_a_plaintext_listener(operation, true).await;
        assert!(failed, "{operation:?}: the call is refused");
        assert_eq!(received, 0, "{operation:?}: no byte reached the endpoint");
    }
}
