//! Tests for [`RemoteClusterClient`](super::RemoteClusterClient) that need no
//! server.
//!
//! What is asserted here is everything about the client that must be true
//! *before* anything is reachable — which is most of invariant I6. The behaviour
//! against a live gear is exercised end to end in
//! `cluster/tests/remote_backends.rs`, because only the gear crate can serve the
//! four services.

use std::collections::BTreeMap;
use std::sync::Arc;

use toolkit_contract::runtime::tls::{BetweenProcesses, ClientTlsContext, TlsRequirement};

use super::RemoteClusterClient;
use crate::cache::CacheConsistency;
use crate::client::ClusterClient;
use crate::error::ClusterError;

/// TEST-NET-1 (RFC 5737), reserved for documentation and guaranteed not to be a
/// live host. Naming it in an endpoint is the strongest available statement that
/// nothing here connects: if construction touched the network, this address is
/// what it would hang or fail on.
const UNROUTABLE: &str = "http://192.0.2.1:9999";

/// A runtime whose reactor is *entered* but never driven.
///
/// This is how "touches no network" is asserted, and the shape is a measured
/// finding rather than a preference: `Endpoint::connect_lazy` needs a Tokio
/// reactor **context** and panics without one (hyper-util's connector asks for
/// the handle at construction). It still performs no I/O, and entering the
/// runtime without ever calling `block_on` is what proves it — nothing under the
/// guard can await, poll a future, or run a task, because nothing is driving one.
fn entered() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a current-thread runtime")
}

#[test]
fn connect_lazy_touches_no_network() {
    // No `block_on` anywhere below: the reactor is entered but never driven, so a
    // constructor that performed I/O could not complete here, and neither could
    // the three factory methods. An unroutable endpoint makes the point twice
    // over.
    let runtime = entered();
    let _reactor = runtime.enter();
    let client = RemoteClusterClient::connect_lazy(UNROUTABLE, None, Some(&plaintext()))
        .expect("a valid endpoint");

    assert!(client.cache_backend("orders").is_ok());
    assert!(client.lock_backend("orders").is_ok());
    assert!(client.leader_election_backend("orders").is_ok());
}

#[test]
fn a_factory_call_names_no_bound_profile_and_still_succeeds() {
    // Nothing is validated at factory time and nothing is fetched: the profile is
    // a request parameter, not a wiring parameter (DESIGN section 3.1). A profile
    // the server does not bind produces a handle whose first *call* reports
    // `ProfileNotBound` - the same answer a bound-then-removed profile gives.
    let runtime = entered();
    let _reactor = runtime.enter();
    let client = RemoteClusterClient::connect_lazy(UNROUTABLE, None, Some(&plaintext()))
        .expect("a valid endpoint");
    assert!(client.cache_backend("no-such-profile").is_ok());
}

/// The event broker logs this error, and the wiring returns it at start-up.
#[test]
fn a_refused_endpoint_is_named_without_its_credentials() {
    let unparsable = RemoteClusterClient::connect_lazy("user:s3cret @hub", None, None)
        .expect_err("a refused endpoint");
    let plaintext = super::lazy_channel(
        "http://user:s3cret@hub:50051/?token=s3cret",
        &super::AddressTls::new(None, true),
    )
    .expect_err("plaintext while TLS is required");
    for (err, shown) in [
        (unparsable, "<unparsable endpoint>"),
        (plaintext, "http://hub:50051"),
    ] {
        let err = err.to_string();
        assert!(err.contains(shown), "{err}");
        assert!(!err.contains("s3cret"), "{err}");
    }
}

#[test]
fn an_invalid_endpoint_is_the_only_construction_failure() {
    let err = RemoteClusterClient::connect_lazy("not a uri at all", None, None)
        .expect_err("a malformed endpoint cannot build a channel");
    assert!(
        matches!(err, ClusterError::InvalidConfig { .. }),
        "expected InvalidConfig, got: {err}"
    );
}

fn tls_context(mode: BetweenProcesses) -> ClientTlsContext {
    ClientTlsContext::new(mode, BTreeMap::new(), None).expect("no default bundle to resolve")
}

/// Settings that allow plaintext on every build, for the tests that are not
/// about TLS: a FIPS build refuses it in the other modes.
fn plaintext() -> ClientTlsContext {
    tls_context(BetweenProcesses::Mesh)
}

/// The plaintext shape of the endpoint `wiring::derive_endpoint` produces: a
/// cluster-internal host name, so not local. The wiring derives `https` under
/// `native`; this constant checks the client's own refusal of the `http` form.
const DERIVED: &str = "http://cluster.platform.svc.cluster.local:9090";

/// Under `native` a plaintext endpoint at a host name is refused by the
/// constructor, so no channel exists and the platform credential is never
/// sent (ADR-0013). Construction is the only place a channel is built, and it
/// runs with no reactor here: a constructor that got as far as tonic's
/// `connect_lazy` would panic instead of returning the error.
#[test]
fn native_refuses_a_plaintext_host_name_before_any_channel_exists() {
    let tls = tls_context(BetweenProcesses::Native);
    for endpoint in [DERIVED, "http://localhost:9090", "http://192.0.2.1:9999"] {
        let err = RemoteClusterClient::connect_lazy(endpoint, None, Some(&tls))
            .expect_err("no plaintext channel off the host under native");
        assert!(
            matches!(err, ClusterError::InvalidConfig { ref reason }
                if reason.contains("cluster endpoint") && reason.contains("native")),
            "{endpoint}: expected InvalidConfig naming native, got: {err}"
        );
    }
}

/// Whether `native` keeps the loopback exemption for a client with no
/// `require_tls` of its own: not on a FIPS build, whose default `require_tls`
/// keeps loopback on TLS too (ADR-0013 "Exemptions"). Read from the toolkit,
/// not restated here.
fn native_default_exempts_loopback() -> bool {
    tls_context(BetweenProcesses::Native).requirement(None) == TlsRequirement::RequiredExceptLocal
}

/// The local exemption: a loopback IP literal is plaintext under `native`
/// unless the FIPS default requires TLS, in which case it is refused before
/// any channel exists.
#[test]
fn native_exempts_a_loopback_ip_literal_only_without_the_fips_default() {
    let runtime = entered();
    let _reactor = runtime.enter();
    let tls = tls_context(BetweenProcesses::Native);
    let exempt = native_default_exempts_loopback();
    for endpoint in ["http://127.0.0.1:9090", "http://[::1]:9090"] {
        let result = RemoteClusterClient::connect_lazy(endpoint, None, Some(&tls));
        if exempt {
            result.unwrap_or_else(|err| panic!("{endpoint}: loopback is exempt, got: {err}"));
        } else {
            let err = result.expect_err("the FIPS default keeps loopback on TLS");
            assert!(
                matches!(err, ClusterError::InvalidConfig { ref reason }
                    if reason.contains("require_tls")),
                "{endpoint}: expected InvalidConfig naming require_tls, got: {err}"
            );
        }
    }
}

/// The policy of a client with no `require_tls` of its own is the toolkit's
/// requirement for the mode: a FIPS build refuses plaintext in every mode
/// except `mesh`, no TLS context (mode `none`) included (ADR-0013 "FIPS
/// behaviour").
#[test]
fn the_process_default_is_the_requirement_of_the_mode() {
    let fips_default = ClientTlsContext::default().requirement(None) == TlsRequirement::Required;
    let require_tls = |context: Option<&ClientTlsContext>| {
        super::AddressTls::process_default(context).require_tls
    };

    assert_eq!(require_tls(None), fips_default, "no context is mode none");
    for (mode, expected) in [
        (BetweenProcesses::None, fips_default),
        (BetweenProcesses::Native, fips_default),
        (BetweenProcesses::Mesh, false),
    ] {
        let context = tls_context(mode);
        assert_eq!(require_tls(Some(&context)), expected, "{mode:?}");
    }
}

/// Mode `none` (and no TLS context at all) keeps the plaintext channel, unless
/// the FIPS default requires TLS: then a plaintext address is refused before
/// any channel exists, as the wiring refuses it. `mesh` keeps plaintext on
/// every build.
#[test]
fn mode_none_keeps_plaintext_only_without_the_fips_default() {
    let runtime = entered();
    let _reactor = runtime.enter();
    let none = tls_context(BetweenProcesses::None);
    let fips_default = none.requirement(None) == TlsRequirement::Required;
    for endpoint in [DERIVED, "http://127.0.0.1:9090"] {
        for context in [None, Some(&none)] {
            let result = RemoteClusterClient::connect_lazy(endpoint, None, context);
            if fips_default {
                let err = result.expect_err("the FIPS default requires TLS in mode none");
                assert!(
                    matches!(err, ClusterError::InvalidConfig { ref reason }
                        if reason.contains("require_tls")),
                    "{endpoint}: expected InvalidConfig naming require_tls, got: {err}"
                );
            } else {
                result.unwrap_or_else(|err| panic!("{endpoint}: mode none, got: {err}"));
            }
        }
        RemoteClusterClient::connect_lazy(endpoint, None, Some(&plaintext()))
            .expect("mesh leaves the encryption to the mesh");
    }
}

/// The secure profile reaches a client built from the process context: with
/// mode `none` only a local address may be dialled, whatever its scheme. No
/// reactor here either: the refusal comes before any channel exists.
#[test]
fn the_secure_profile_with_mode_none_refuses_every_remote_address() {
    let strict = tls_context(BetweenProcesses::None).with_secure_profile(true);
    for endpoint in [
        DERIVED,
        "https://cluster.platform.svc.cluster.local:9090",
        "https://localhost:9090",
    ] {
        let err = RemoteClusterClient::connect_lazy(endpoint, None, Some(&strict))
            .expect_err("the profile keeps mode none on the host");
        assert!(
            matches!(err, ClusterError::InvalidConfig { ref reason }
                if reason.contains("secure profile")),
            "{endpoint}: expected InvalidConfig naming the profile, got: {err}"
        );
    }
}

/// An `https` endpoint goes through the TLS connector, under every mode: the
/// first bytes on the wire are a TLS handshake record, not an h2c preface
/// carrying the platform credential in cleartext.
#[tokio::test]
async fn an_https_endpoint_speaks_tls_on_the_wire() {
    for mode in [BetweenProcesses::None, BetweenProcesses::Native] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback listener");
        let port = listener.local_addr().expect("a bound address").port();
        let tls = tls_context(mode);
        let client = RemoteClusterClient::connect_lazy(
            &format!("https://127.0.0.1:{port}"),
            None,
            Some(&tls),
        )
        .expect("an https endpoint is accepted with a TLS connector");

        let call = tokio::spawn(async move { client.descriptor("orders").await });
        let (mut socket, _) = listener.accept().await.expect("the client dials");
        let mut first = [0_u8; 3];
        tokio::io::AsyncReadExt::read_exact(&mut socket, &mut first)
            .await
            .expect("the client writes first");
        // A TLS handshake record: content type 22, legacy version 3.x.
        assert_eq!(
            first[0], 0x16,
            "{mode:?}: expected a TLS record, got {first:?}"
        );
        assert_eq!(
            first[1], 0x03,
            "{mode:?}: expected a TLS record, got {first:?}"
        );
        drop(socket);
        let result = call.await.expect("the call task completes");
        assert!(result.is_err(), "{mode:?}: no handshake was answered");
    }
}

#[test]
fn the_sync_accessors_fail_safe_before_a_descriptor_is_fetched() {
    // The accessors read the descriptor cache and cannot fetch (DESIGN section
    // 5.5), so what they answer with nothing cached is a real decision: the
    // *weaker* reading in every case, so a declared requirement fails rather than
    // being falsely satisfied.
    let runtime = entered();
    let _reactor = runtime.enter();
    let client = RemoteClusterClient::connect_lazy(UNROUTABLE, None, Some(&plaintext()))
        .expect("a valid endpoint");

    let cache = client.cache_backend("orders").expect("a handle");
    assert_eq!(cache.consistency(), CacheConsistency::EventuallyConsistent);
    assert!(!cache.features().prefix_watch());
    assert_eq!(cache.provider_name(), "unknown");

    let lock = client.lock_backend("orders").expect("a handle");
    assert!(!lock.features().linearizable);
    assert_eq!(lock.provider_name(), "unknown");

    let leader = client.leader_election_backend("orders").expect("a handle");
    assert!(!leader.features().linearizable);
    assert_eq!(leader.provider_name(), "unknown");
}

#[test]
fn every_factory_hands_back_a_trait_object() {
    // Invariant I4: no consumer names a `Remote*Backend`. The types are private to
    // the crate, so the only thing that *can* come back is the trait object -
    // these bindings are the compile-time statement of it.
    let runtime = entered();
    let _reactor = runtime.enter();
    let client = RemoteClusterClient::connect_lazy(UNROUTABLE, None, Some(&plaintext()))
        .expect("a valid endpoint");

    let _cache: Arc<dyn crate::cache::ClusterCacheBackend> =
        client.cache_backend("orders").expect("a handle");
    let _lock: Arc<dyn crate::lock::DistributedLockBackend> =
        client.lock_backend("orders").expect("a handle");
    let _leader: Arc<dyn crate::leader::LeaderElectionBackend> =
        client.leader_election_backend("orders").expect("a handle");
}

#[tokio::test]
async fn an_unreachable_cluster_is_a_retryable_provider_error() {
    // The exit criterion: a transport failure with no canonical body decodes as
    // `Provider{ConnectionLost}` and is therefore retryable, so an unreachable
    // cluster gear behaves for a consumer exactly like an unreachable Postgres -
    // same recovery path, no new consumer branch (DESIGN section 6.9).
    //
    // Port 1 on loopback refuses immediately, which keeps the test fast and makes
    // the failure a connection error rather than a timeout.
    let client = RemoteClusterClient::connect_lazy("http://127.0.0.1:1", None, Some(&plaintext()))
        .expect("a valid endpoint");
    let cache = client.cache_backend("orders").expect("a handle");

    let err = cache
        .get("ledger")
        .await
        .expect_err("nothing is listening there");
    assert!(
        matches!(
            err,
            ClusterError::Provider {
                kind: crate::error::ProviderErrorKind::ConnectionLost,
                ..
            }
        ),
        "expected Provider{{ConnectionLost}}, got: {err}"
    );
    assert!(err.is_retryable(), "and it must be retryable");
}

#[tokio::test]
async fn a_descriptor_fetch_against_an_unreachable_cluster_reports_the_same() {
    // `descriptor()` is the only `async` member of the trait and the only thing
    // `resolve()` awaits. It must fail like any other call rather than hanging:
    // startup never blocks on cluster reachability (invariant I6).
    let client = RemoteClusterClient::connect_lazy("http://127.0.0.1:1", None, Some(&plaintext()))
        .expect("a valid endpoint");

    let err = client
        .descriptor("orders")
        .await
        .expect_err("nothing is listening there");
    assert!(
        err.is_retryable(),
        "expected a retryable failure, got: {err}"
    );
}

/// H1 (cluster-level): a `DescribeProfiles` response whose `cache.features` is
/// omitted must surface a **decode error**, not decode to all-false capability
/// flags that `resolve()` would later misdiagnose as `CapabilityNotMet`.
///
/// This is the exact two-level chain H1 is about:
/// `ProfileDescriptor.cache` (required message, present) →
/// `CacheDescriptor.features` (required message, absent). Before the fix the
/// top-level decode delegated to the infallible `From` one level in, which
/// `.unwrap_or_default()`s the absent `features` to all-false — an `Ok` that a
/// consumer then reads as a capability mismatch. After the fix the decode
/// recurses and reports the wire-shape problem where it belongs.
#[test]
fn describe_profiles_omitting_cache_features_is_a_decode_error_not_capability_not_met() {
    use crate::dto::DescribeProfilesResponse;
    use crate::grpc::stubs::profile;

    let proto = profile::DescribeProfilesResponse {
        generation: 1,
        profiles: vec![profile::ProfileDescriptor {
            name: "orders".to_owned(),
            // Cache binding is present, but its required `features` message is
            // absent — the nested omission the shallow guarantee misses.
            cache: Some(profile::CacheDescriptor {
                features: None,
                ..Default::default()
            }),
            lock: Some(profile::LockDescriptor {
                features: Some(profile::WireLockFeatures::default()),
                ..Default::default()
            }),
            leader_election: Some(profile::LeaderElectionDescriptor {
                features: Some(profile::WireLeaderElectionFeatures::default()),
                ..Default::default()
            }),
            ..Default::default()
        }],
    };

    let result = super::decode::<DescribeProfilesResponse, _>(proto);
    assert!(
        matches!(result, Err(ClusterError::Provider { .. })),
        "omitting cache.features must be a decode error, not a default that reads \
         as CapabilityNotMet later; got {result:?}",
    );
}

/// A resolver that counts invalidations and is never asked for an address.
struct CountingResolver(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl toolkit::discovery::EndpointResolver for CountingResolver {
    async fn resolve_endpoint(
        &self,
        _gear: &str,
    ) -> Result<Option<String>, toolkit::discovery::ResolveError> {
        Ok(None)
    }

    async fn resolve_grpc_endpoint(
        &self,
        _service: &str,
    ) -> Result<Option<String>, toolkit::discovery::ResolveError> {
        Ok(None)
    }

    fn invalidate(&self, _target: &toolkit::discovery::ResolveTarget) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A body that yields its frames in order, then ends.
struct Frames(std::collections::VecDeque<Result<bytes::Bytes, tonic::Status>>);

impl http_body::Body for Frames {
    type Data = bytes::Bytes;
    type Error = tonic::Status;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        std::task::Poll::Ready(
            self.0
                .pop_front()
                .map(|frame| frame.map(http_body::Frame::data)),
        )
    }
}

fn resolving_channel(
    resolver: Arc<dyn toolkit::discovery::EndpointResolver>,
) -> Arc<super::ResolvingChannel> {
    Arc::new(super::ResolvingChannel {
        resolver,
        target: toolkit::discovery::ResolveTarget::grpc(crate::wiring::CLUSTER_GEAR, "cluster"),
        tls: super::AddressTls::default(),
        interceptor: super::credential_interceptor(None),
        channels: std::sync::Mutex::new(Vec::new()),
        last_invalidated: std::sync::Mutex::new(None),
    })
}

/// Polls `body` to its end and returns how many error frames it yielded.
async fn drain(mut body: tonic::body::Body) -> usize {
    use http_body::Body as _;
    let mut errors = 0;
    while let Some(frame) =
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx)).await
    {
        if frame.is_err() {
            errors += 1;
        }
    }
    errors
}

/// A transport failure after the response headers (a watch whose connection
/// breaks) drops the cached address once; later error frames do not add more.
#[tokio::test]
async fn a_body_that_fails_while_streaming_drops_the_cached_address_once() {
    let resolver = Arc::new(CountingResolver(std::sync::atomic::AtomicUsize::new(0)));
    let frames = Frames(
        [
            Ok(bytes::Bytes::from_static(b"item")),
            Err(tonic::Status::unavailable("connection reset")),
            Err(tonic::Status::unavailable("connection reset")),
        ]
        .into(),
    );
    let body = super::InvalidatingBody::wrap(
        tonic::body::Body::new(frames),
        resolving_channel(resolver.clone()),
    );

    assert_eq!(drain(body).await, 2, "the error frames reach the caller");
    assert_eq!(resolver.0.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// A body that ends cleanly leaves the cached address alone.
#[tokio::test]
async fn a_body_that_ends_cleanly_keeps_the_cached_address() {
    let resolver = Arc::new(CountingResolver(std::sync::atomic::AtomicUsize::new(0)));
    let frames = Frames([Ok(bytes::Bytes::from_static(b"item"))].into());
    let body = super::InvalidatingBody::wrap(
        tonic::body::Body::new(frames),
        resolving_channel(resolver.clone()),
    );

    assert_eq!(drain(body).await, 0);
    assert_eq!(resolver.0.load(std::sync::atomic::Ordering::SeqCst), 0);
}

// Addresses from a resolver under the TLS mode (ADR-0013)

/// A resolver that returns whatever address the test put in last, as a
/// directory whose record changes.
struct MovingResolver(std::sync::Mutex<String>);

impl MovingResolver {
    fn at(uri: &str) -> Arc<Self> {
        Arc::new(Self(std::sync::Mutex::new(uri.to_owned())))
    }

    fn move_to(&self, uri: &str) {
        uri.clone_into(&mut self.0.lock().expect("not poisoned"));
    }
}

#[async_trait::async_trait]
impl toolkit::discovery::EndpointResolver for MovingResolver {
    async fn resolve_endpoint(
        &self,
        _gear: &str,
    ) -> Result<Option<String>, toolkit::discovery::ResolveError> {
        Ok(None)
    }

    async fn resolve_grpc_endpoint(
        &self,
        _service: &str,
    ) -> Result<Option<String>, toolkit::discovery::ResolveError> {
        Ok(Some(self.0.lock().expect("not poisoned").clone()))
    }
}

/// A platform credential that counts how often it is read.
fn counted_credential() -> (
    toolkit_contract::runtime::config::InternalTokenProvider,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    use toolkit_contract::runtime::config::{CredentialState, InternalTokenProvider};
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&reads);
    let provider = InternalTokenProvider::new(move || {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        CredentialState::Available("platform-credential".to_owned().into())
    });
    (provider, reads)
}

async fn loopback_listener() -> (tokio::net::TcpListener, u16) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a loopback listener");
    let port = listener.local_addr().expect("a bound address").port();
    (listener, port)
}

/// Under `native` a plaintext host name the directory returns is refused for
/// the RPC that resolved it: no connection is opened and the platform
/// credential is not even read. `localhost` gets no exemption by name.
#[tokio::test]
async fn native_refuses_a_plaintext_host_name_from_the_directory() {
    let fixture = crate::tls_fixture::TlsFixture::new();
    let (listener, port) = loopback_listener().await;
    let (credential, reads) = counted_credential();
    let resolver = MovingResolver::at(DERIVED);
    let client = RemoteClusterClient::resolving(
        Arc::clone(&resolver) as Arc<dyn toolkit::discovery::EndpointResolver>,
        "cluster",
        Some(&credential),
        super::AddressTls::new(Some(&fixture.context(BetweenProcesses::Native)), false),
    );

    for uri in [DERIVED.to_owned(), format!("http://localhost:{port}")] {
        resolver.move_to(&uri);
        let err = client
            .descriptor("orders")
            .await
            .expect_err("no plaintext call off the host under native");
        let message = err.to_string();
        assert!(
            message.contains(&uri) && message.contains("native"),
            "the error names the address and the mode: {message}"
        );
    }
    let dialled =
        tokio::time::timeout(std::time::Duration::from_millis(200), listener.accept()).await;
    assert!(dialled.is_err(), "the refused address was dialled");
    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// The local exemption holds for a resolved address too, while no independent
/// requirement applies: a loopback IP literal is dialled in plaintext (the
/// HTTP/2 preface is the first thing written). On a FIPS build the default
/// `require_tls` refuses it like any other plaintext address.
#[tokio::test]
async fn native_exempts_a_loopback_literal_from_the_directory_without_the_fips_default() {
    let fixture = crate::tls_fixture::TlsFixture::new();
    let (listener, port) = loopback_listener().await;
    let (credential, reads) = counted_credential();
    let client = RemoteClusterClient::resolving(
        MovingResolver::at(&format!("http://127.0.0.1:{port}")),
        "cluster",
        Some(&credential),
        super::AddressTls::process_default(Some(&fixture.context(BetweenProcesses::Native))),
    );

    if !native_default_exempts_loopback() {
        assert_loopback_refused(&client, &listener, &reads).await;
        return;
    }
    let call = tokio::spawn(async move { client.descriptor("orders").await });
    let (mut socket, _) = listener.accept().await.expect("the client dials");
    let mut first = [0_u8; 3];
    tokio::io::AsyncReadExt::read_exact(&mut socket, &mut first)
        .await
        .expect("the client writes first");
    assert_eq!(&first, b"PRI", "an HTTP/2 preface in plaintext");
    call.abort();
}

/// An explicit `require_tls: true` removes the loopback exemption under
/// `native` on every build: the loopback address the directory returns is
/// refused, nothing is dialled and the platform credential is not read.
#[tokio::test]
async fn native_with_an_explicit_require_tls_refuses_a_loopback_address_from_the_directory() {
    let fixture = crate::tls_fixture::TlsFixture::new();
    let (listener, port) = loopback_listener().await;
    let (credential, reads) = counted_credential();
    let client = RemoteClusterClient::resolving(
        MovingResolver::at(&format!("http://127.0.0.1:{port}")),
        "cluster",
        Some(&credential),
        super::AddressTls::new(Some(&fixture.context(BetweenProcesses::Native)), true),
    );
    assert_loopback_refused(&client, &listener, &reads).await;
}

/// Asserts that a call of `client` is refused for `require_tls`, that nothing
/// dialled `listener`, and that the platform credential was never read.
async fn assert_loopback_refused(
    client: &RemoteClusterClient,
    listener: &tokio::net::TcpListener,
    reads: &std::sync::atomic::AtomicUsize,
) {
    let err = client
        .descriptor("orders")
        .await
        .expect_err("TLS is required for loopback too");
    assert!(err.to_string().contains("require_tls"), "{err}");
    let dialled =
        tokio::time::timeout(std::time::Duration::from_millis(200), listener.accept()).await;
    assert!(dialled.is_err(), "the refused address was dialled");
    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// An `https` address from the directory connects over mTLS with the client's
/// bundle. Each address is checked on its own: the plaintext record the
/// directory held before is refused, the corrected one works.
#[tokio::test]
async fn an_https_address_from_the_directory_connects_over_mtls() {
    let fixture = crate::tls_fixture::TlsFixture::new();
    let mut listener = fixture.mtls_listener().await;
    let resolver = MovingResolver::at(DERIVED);
    let client = RemoteClusterClient::resolving(
        Arc::clone(&resolver) as Arc<dyn toolkit::discovery::EndpointResolver>,
        "cluster",
        None,
        super::AddressTls::new(Some(&fixture.context(BetweenProcesses::Native)), false),
    );
    client
        .descriptor("orders")
        .await
        .expect_err("the plaintext record is refused");

    resolver.move_to(&listener.uri());
    let call = tokio::spawn(async move { client.descriptor("orders").await });
    listener.assert_mtls_connection().await;
    call.abort();
}

/// A directory that takes every lookup and never answers.
struct StalledDirectory;

#[async_trait::async_trait]
impl toolkit::discovery::EndpointResolver for StalledDirectory {
    async fn resolve_endpoint(
        &self,
        _gear: &str,
    ) -> Result<Option<String>, toolkit::discovery::ResolveError> {
        std::future::pending().await
    }

    async fn resolve_grpc_endpoint(
        &self,
        _service: &str,
    ) -> Result<Option<String>, toolkit::discovery::ResolveError> {
        std::future::pending().await
    }
}

/// No RPC deadline covers the lookup, so it has a bound of its own.
#[tokio::test(start_paused = true)]
async fn a_stalled_directory_lookup_fails_the_rpc_as_unavailable() {
    let channel = resolving_channel(Arc::new(StalledDirectory));
    let started = tokio::time::Instant::now();

    let status = channel.channel().await.expect_err("nothing was resolved");

    assert_eq!(status.code(), tonic::Code::Unavailable);
    assert_eq!(started.elapsed(), super::CONNECT_TIMEOUT);
}
