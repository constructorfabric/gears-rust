//! [`RemoteClusterClient`] — Profile 3's half of the process seam
//! (DESIGN.md).
//!
//! The counterpart of the gear's `LocalClusterClient`: the same
//! [`ClusterClient`] trait, the same three factory methods, and the same
//! `descriptor()`. What differs is only what a factory call produces — a
//! `Remote*Backend` over this client's channel instead of the profile's real
//! backend `Arc`. A consumer's source file cannot tell the two apart, which is
//! invariant I1.
//!
//! # Nothing here touches the network
//!
//! [`connect_lazy`](RemoteClusterClient::connect_lazy) builds a lazy channel and
//! the factory methods clone handles. **Startup never blocks on cluster
//! reachability** (invariant I6): the registration that builds this client runs
//! in the framework's wiring phase, and a cluster that is not up yet must not
//! stop a consumer from starting. The first RPC is what connects.
//!
//! One measured caveat for `K3`: `connect_lazy` needs a Tokio **reactor context**
//! and panics without one, because hyper-util's connector asks for the runtime
//! handle at construction. It performs no I/O — the tests enter a runtime and
//! never drive it — but the registration replay must run inside a runtime, which
//! the host's wiring phase does.
//!
//! # One channel, four stubs
//!
//! A [`Channel`] multiplexes over HTTP/2, so one per process serves every
//! profile and every primitive; the stub clients are thin wrappers over it and
//! cloning one is a refcount. That is why the profile rides on each *request*
//! rather than being wired per profile (§3.1): nothing here is per-profile except
//! the interned name a backend handle carries.
//!
//! # No RPC deadline is set, and that is deliberate
//!
//! The endpoint carries a **connect** timeout, which bounds establishing the
//! TCP/TLS connection and nothing else. No per-call deadline is set, for two
//! reasons that pull the same way:
//!
//! - `Lock` waits **server-side** for up to the caller's `timeout_ms` (§6.5), so
//!   any client deadline shorter than that would sever an acquisition the server
//!   was about to grant;
//! - a watch is long-lived and must carry no RPC timeout at all (§6.10).
//!
//! A default unary deadline belongs with the policy stack §12.9 sketches, which
//! is #4084's to supply and is not wired here yet.
//!
//! What the endpoint *does* now carry is **HTTP/2 keepalive** (`lazy_channel`
//! below): a channel-level liveness probe, not a per-call deadline. It lets the
//! transport discover a half-open connection and fail its RPCs promptly instead
//! of hanging them, which matters most for the renewal pump — but it is defence
//! in depth, because the pump bounds each `renew`/`join_once` itself and holds
//! leadership only to the lease deadline regardless (B6). Keepalive is
//! configured here rather than in `toolkit-transport-grpc`, which cluster-sdk
//! does not modify.
//!
//! # A fixed address or a resolved one
//!
//! [`connect_lazy`](RemoteClusterClient::connect_lazy) pins one address: the
//! Kubernetes DNS name, a static `grpc_endpoint`, or an address a composition
//! chose. `RemoteClusterClient::resolving`, used by the wiring, asks an
//! [`EndpointResolver`] (the service directory) for the address on every RPC
//! and keeps one lazy channel per address it was given, the same rule the
//! generated `DirectoryResolvingClient` follows. Resolution sits under the
//! stubs, in `ClusterChannel`, so the backend handles, which each keep a stub,
//! follow a moved cluster process without being rebuilt. An RPC made while
//! the directory has no address fails with `Unavailable`, which the codec maps to
//! a retryable error, and so does one whose lookup takes longer than the connect
//! timeout; a transport failure drops the resolver's cached answer so
//! the next RPC asks again.
//!
//! # Every address is checked against the TLS mode
//!
//! Both routes build their channels in one place (`lazy_channel`), which first
//! checks the address against the process TLS settings and the client's
//! `require_tls` (`AddressTls`, ADR-0013). An `https` address connects over TLS
//! with the client's bundle; a refused address gets no channel. A fixed address
//! is checked at construction, an address from the directory when its channel is
//! built. The credential interceptor sits on the channel of one address, under
//! the resolution, so the platform credential is attached only to a request whose
//! address passed the check.

use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tonic::body::Body;
use tonic::codegen::{BoxFuture, Service, StdError, http};
use tonic::service::interceptor::InterceptedService;
use tonic::transport::{Channel, Endpoint};
use toolkit::discovery::{EndpointResolver, ResolveTarget};
use toolkit_contract::runtime::config::InternalTokenProvider;
use toolkit_contract::runtime::platform_credential::internal_auth_interceptor;
use toolkit_contract::runtime::resolving::resolve_within;
use toolkit_contract::runtime::tls::{BetweenProcesses, ClientTlsContext, TlsRequirement};
use toolkit_security::tls::redact_endpoint;
use toolkit_transport_grpc::InternalAuthInterceptor;

use crate::cache::ClusterCacheBackend;
use crate::client::ClusterClient;
use crate::client::backends::{RemoteCacheBackend, RemoteLeaderElectionBackend, RemoteLockBackend};
use crate::descriptors::DescriptorCache;
use crate::dto::{DescribeProfilesRequest, DescribeProfilesResponse, ProfileDescriptor};
use crate::error::ClusterError;
use crate::grpc::stubs;
use crate::intern::intern_existing;
use crate::leader::LeaderElectionBackend;
use crate::lock::DistributedLockBackend;

/// How long a connection attempt may take before it is abandoned, and how long
/// the directory lookup for its address may take before that.
///
/// A *connection* bound, not a request deadline — see the [module docs](self).
/// It exists so a wedged endpoint fails an RPC promptly instead of hanging it,
/// and it is generous enough that a cold DNS lookup plus TLS handshake inside a
/// cluster fits comfortably.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// HTTP/2 keepalive PING interval and its per-PING answer deadline, plus
/// keepalive while the connection is idle.
///
/// Defence in depth for B6, not the load-bearing part of it: the renewal pump
/// already bounds every `renew`/`join_once` with a per-RPC timeout and takes the
/// claim at its deadline regardless, so leadership validity never depends on the
/// transport noticing a dead peer. Keepalive is what lets the *transport* notice
/// a half-open connection promptly — a wedged NAT or a silently-dropped peer —
/// and fail in-flight and future RPCs rather than hanging them until the kernel
/// gives up, which shortens recovery for every call on the channel, watches
/// included. Configured here on the endpoint (cluster-sdk owns this seam);
/// `toolkit-transport-grpc`'s endpoint builder is deliberately not touched.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(5);

/// Addresses a resolving channel keeps a channel for at once. Covers the
/// instances a directory rotates between; the oldest one goes first. The same
/// bound as the generated resolving client's.
const MAX_ENDPOINTS: usize = 16;

/// A transport failure drops the resolver's answer at most this often, so a dead
/// address under load does not turn every RPC into a directory round trip. The
/// same window as the generated resolving client's.
const INVALIDATE_DEBOUNCE: Duration = Duration::from_secs(1);

/// The TLS rules every cluster address is checked against before a channel to
/// it exists (ADR-0013).
#[derive(Clone, Debug, Default)]
pub(crate) struct AddressTls {
    /// The process TLS settings: the mode, and the default bundle an `https`
    /// address connects with.
    context: ClientTlsContext,
    /// Refuse every plaintext address, a local one included.
    require_tls: bool,
}

impl AddressTls {
    /// `context` is the process TLS settings (`None`, as outside a host
    /// runtime, is mode `none`). `require_tls` adds the client's own setting to
    /// the rule of the mode.
    pub(crate) fn new(context: Option<&ClientTlsContext>, require_tls: bool) -> Self {
        Self {
            context: context.cloned().unwrap_or_default(),
            require_tls,
        }
    }

    /// The rules of a client with no `require_tls` of its own: the mode's.
    /// Under `native` a loopback address keeps its plaintext exemption only
    /// while no independent requirement applies, so on a FIPS build, whose
    /// default `require_tls` is `true`, it must use TLS too (ADR-0013
    /// "Exemptions"). The other modes keep their own rule, as the toolkit's
    /// process-level clients do.
    pub(crate) fn process_default(context: Option<&ClientTlsContext>) -> Self {
        let context = context.cloned().unwrap_or_default();
        let require_tls = context.mode() == BetweenProcesses::Native
            && context.requirement(None) == TlsRequirement::Required;
        Self {
            context,
            require_tls,
        }
    }
}

/// Checks `endpoint` against `tls` and builds a lazy channel to it. The only
/// place a cluster channel is built. Performs no I/O.
///
/// # Errors
/// [`ClusterError::InvalidConfig`] if `endpoint` is refused by the TLS mode or
/// by `require_tls`, its TLS config cannot be built, or it is not a usable URI.
fn lazy_channel(endpoint: &str, tls: &AddressTls) -> Result<Channel, ClusterError> {
    let shown = redact_endpoint(endpoint);
    let connector = tls
        .context
        .process_grpc_connector("cluster", endpoint)
        .map_err(|reason| ClusterError::InvalidConfig { reason })?;
    if connector.is_none() && tls.require_tls {
        return Err(ClusterError::InvalidConfig {
            reason: format!(
                "cluster endpoint `{shown}` is not an `https://` address and `require_tls` \
                 is in effect (`gears.cluster-sdk.clients.consumes.cluster.require_tls`, or \
                 the default of a FIPS build). Use an `https://` address, or set \
                 `require_tls: false` where the path to the cluster process is protected by \
                 other means (a private network)"
            ),
        });
    }
    let configured = Endpoint::from_shared(endpoint.to_owned())
        .map_err(|err| ClusterError::InvalidConfig {
            reason: format!("cluster endpoint `{shown}` is not a valid URI: {err}"),
        })?
        .connect_timeout(CONNECT_TIMEOUT)
        .http2_keep_alive_interval(KEEPALIVE_INTERVAL)
        .keep_alive_timeout(KEEPALIVE_TIMEOUT)
        .keep_alive_while_idle(true);
    // tonic has no TLS features: an `https` endpoint goes through the TLS
    // connector, never tonic's own (which would send h2c in cleartext).
    Ok(match connector {
        Some(connector) => configured.connect_with_connector_lazy(connector),
        None => configured.connect_lazy(),
    })
}

/// A channel to one checked address. Every request it sends passes through the
/// platform-plane credential interceptor.
///
/// The interceptor is applied *unconditionally* — `InternalAuthInterceptor::disabled()`
/// when there is no credential — so the type stays uniform.
type AuthChannel = InterceptedService<Channel, InternalAuthInterceptor>;

/// The transport under every stub: one fixed lazy channel, or a channel per
/// address an [`EndpointResolver`] returns. See the [module docs](self).
#[derive(Clone)]
pub(crate) struct ClusterChannel(Route);

#[derive(Clone)]
enum Route {
    Fixed(AuthChannel),
    Resolving(Arc<ResolvingChannel>),
}

/// Hand-written because [`InternalAuthInterceptor`] is deliberately not `Debug`:
/// it closes over the credential source. A fixed channel prints the
/// interceptor's type name, never a value; a resolving one prints its target.
impl std::fmt::Debug for ClusterChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Route::Fixed(channel) => f.debug_tuple("Fixed").field(channel).finish(),
            Route::Resolving(resolving) => f
                .debug_struct("Resolving")
                .field("target", &resolving.target)
                .finish_non_exhaustive(),
        }
    }
}

impl Service<http::Request<Body>> for ClusterChannel {
    type Response = http::Response<Body>;
    type Error = StdError;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        match &mut self.0 {
            Route::Fixed(channel) => channel.poll_ready(cx).map_err(Into::into),
            // Readiness belongs to the per-address channel, which `call` drives
            // once it knows the address.
            Route::Resolving(_) => Poll::Ready(Ok(())),
        }
    }

    fn call(&mut self, request: http::Request<Body>) -> Self::Future {
        match &mut self.0 {
            Route::Fixed(channel) => {
                let response = channel.call(request);
                Box::pin(async move { Ok(response.await?.map(Body::new)) })
            }
            Route::Resolving(resolving) => {
                let resolving = Arc::clone(resolving);
                Box::pin(ResolvingChannel::call(resolving, request))
            }
        }
    }
}

/// Resolves the cluster address for each RPC and keeps a lazy channel per
/// address.
struct ResolvingChannel {
    resolver: Arc<dyn EndpointResolver>,
    target: ResolveTarget,
    /// Checked for each address before its channel is built.
    tls: AddressTls,
    /// The platform credential, attached by the channel of each address.
    interceptor: InternalAuthInterceptor,
    /// Channels by address, most recently built first.
    channels: Mutex<Vec<(String, AuthChannel)>>,
    /// When the resolver's answer was last dropped.
    last_invalidated: Mutex<Option<Instant>>,
}

impl ResolvingChannel {
    /// Sends `request` to the address the resolver gives now.
    ///
    /// A transport failure drops the resolver's cached answer, so the next call
    /// looks the address up again: before the response headers (readiness or the
    /// call itself) and after them, while the body streams (a watch whose
    /// connection breaks), through [`InvalidatingBody`].
    async fn call(
        self: Arc<Self>,
        request: http::Request<Body>,
    ) -> Result<http::Response<Body>, StdError> {
        let mut channel = self.channel().await?;
        if let Err(err) = std::future::poll_fn(|cx| channel.poll_ready(cx)).await {
            self.invalidate();
            return Err(err.into());
        }
        match channel.call(request).await {
            Ok(response) => Ok(response.map(|body| InvalidatingBody::wrap(Body::new(body), self))),
            Err(err) => {
                self.invalidate();
                Err(err.into())
            }
        }
    }

    /// The channel for the address the resolver gives now.
    ///
    /// # Errors
    /// `Unavailable` when the resolver has no address, cannot answer, or does
    /// not answer within [`CONNECT_TIMEOUT`], and `Internal` when the address it
    /// returned is not a usable URI or is refused by the TLS rules; such an
    /// address gets no channel. The client takes a [`tonic::Status`] returned by
    /// the transport as the RPC's status.
    async fn channel(&self) -> Result<AuthChannel, tonic::Status> {
        let uri = match resolve_within(&*self.resolver, &self.target, CONNECT_TIMEOUT).await {
            Ok(Some(uri)) => uri,
            Ok(None) => {
                self.clear();
                return Err(tonic::Status::unavailable(format!(
                    "no address for the cluster gear: gRPC service `{}` is not registered \
                     in the service directory",
                    self.service()
                )));
            }
            Err(err) => {
                tracing::warn!(target = ?self.target, error = %err, "cluster: directory lookup failed");
                self.clear();
                return Err(tonic::Status::unavailable(format!(
                    "no address for the cluster gear: {err}"
                )));
            }
        };
        let mut channels = self.channels.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, channel)) = channels.iter().find(|(cached, _)| *cached == uri) {
            return Ok(channel.clone());
        }
        let channel = lazy_channel(&uri, &self.tls)
            .map_err(|err| tonic::Status::internal(err.to_string()))?;
        let channel = InterceptedService::new(channel, self.interceptor.clone());
        tracing::debug!(
            endpoint = %redact_endpoint(&uri),
            "cluster: built a channel for a resolved address"
        );
        channels.insert(0, (uri, channel.clone()));
        channels.truncate(MAX_ENDPOINTS);
        Ok(channel)
    }

    fn service(&self) -> &str {
        match &self.target {
            ResolveTarget::Grpc { service, .. } => service,
            other => other.gear(),
        }
    }

    /// Drops every channel, so an address the directory no longer returns is
    /// not kept alive.
    fn clear(&self) {
        self.channels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Drops the resolver's cached answer after a transport failure, debounced.
    fn invalidate(&self) {
        let now = Instant::now();
        {
            let mut last = self
                .last_invalidated
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if last.is_some_and(|at| now.saturating_duration_since(at) < INVALIDATE_DEBOUNCE) {
                return;
            }
            *last = Some(now);
        }
        self.resolver.invalidate(&self.target);
    }
}

/// A response body that drops the resolver's cached address when the transport
/// fails after the response headers arrived.
///
/// A gRPC status travels in the trailers, so an error frame from the body is a
/// transport failure (a reset or lost connection), never an application error.
/// The first one invalidates, debounced like every other invalidation; later
/// ones and a clean end do nothing.
struct InvalidatingBody {
    inner: Body,
    /// Taken by the first error frame.
    channel: Option<Arc<ResolvingChannel>>,
}

impl InvalidatingBody {
    fn wrap(inner: Body, channel: Arc<ResolvingChannel>) -> Body {
        Body::new(Self {
            inner,
            channel: Some(channel),
        })
    }
}

impl http_body::Body for InvalidatingBody {
    type Data = bytes::Bytes;
    type Error = tonic::Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        if matches!(polled, Poll::Ready(Some(Err(_))))
            && let Some(channel) = self.channel.take()
        {
            channel.invalidate();
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// The generated cache stub, over the one process channel.
pub(crate) type CacheStub =
    stubs::cache::cluster_cache_api_client::ClusterCacheApiClient<ClusterChannel>;
/// The generated lock stub.
pub(crate) type LockStub =
    stubs::lock::distributed_lock_api_client::DistributedLockApiClient<ClusterChannel>;
/// The generated leader-election stub.
pub(crate) type LeaderStub =
    stubs::leader::leader_election_api_client::LeaderElectionApiClient<ClusterChannel>;
/// The generated profile stub.
type ProfileStub =
    stubs::profile::cluster_profile_api_client::ClusterProfileApiClient<ClusterChannel>;

/// Names this client in the `Unavailable` warning `resolve_for_attach` emits. The
/// interceptor runs before the method is known, so there is no per-RPC label.
const RPC_LABEL: &str = "cluster";

/// The credential interceptor of every channel. The shared adapter applies
/// `resolve_for_attach`, so cluster attaches exactly like every generated client.
fn credential_interceptor(provider: Option<&InternalTokenProvider>) -> InternalAuthInterceptor {
    internal_auth_interceptor(provider, RPC_LABEL)
}

/// The placeholder an unbound profile name resolves to when it was never interned
/// from the process's own configured set. A caller looping over made-up profile
/// names must not grow the leaked intern table (invariant I15), so the name is
/// looked up rather than promoted — see [`intern_existing`](crate::intern::intern_existing).
const UNKNOWN_PROFILE: &str = "<unknown>";

/// [`ClusterClient`] over a gRPC channel to the deployed cluster gear (§12.9).
///
/// Registered under `dyn ClusterClient` by cluster-sdk's `ConsumerRegistration`
/// (item `K3`) — unless a local implementation is already there, in which case
/// local wins and no channel is ever built (§4.9.3).
#[derive(Clone, Debug)]
pub struct RemoteClusterClient {
    /// Carries the process's platform-plane credential source, which it attaches
    /// to each request once the address is known and checked.
    channel: ClusterChannel,
    /// Shared with every backend handle this client produces, so one
    /// `DescribeProfiles` serves all three primitives of every profile (§5.5).
    descriptors: Arc<DescriptorCache>,
}

impl RemoteClusterClient {
    /// Builds a client against `endpoint` **without connecting** (invariant I6).
    ///
    /// `endpoint` is an origin such as `http://cluster.platform.svc.cluster.local:9090`;
    /// choosing it is the wiring's job, not this type's (§3.17.4). The cluster
    /// gear owns no endpoint configuration key (invariant I9); a static address
    /// comes from the host's `clients.consumes` configuration of the consumer.
    ///
    /// `internal_token_provider` is the process's platform-plane credential source
    /// (`cpt-cf-adr-two-plane-auth`), threaded in by the runtime through
    /// `wiring::wire`. Every method on the cluster contract is platform-plane, so
    /// the credential is attached to *every* outbound call, by an interceptor on
    /// the channel: no call site can forget it, and streaming RPCs are covered like
    /// unary ones. `None` (Profile 1 / in-process, or no credential configured)
    /// attaches nothing.
    ///
    /// `client_tls` is the process TLS context (ADR-0013), checked before any
    /// channel exists
    /// ([`ClientTlsContext::process_grpc_connector`]): an `https` endpoint
    /// connects over TLS with the default client bundle (`tls.client.bundle`,
    /// or the `WebPKI` roots without one); under `tls.between_processes:
    /// native` a plaintext endpoint is refused unless it is a loopback IP
    /// literal or a UDS (`unix:`), and on a FIPS build, whose default
    /// `require_tls` is `true`, a loopback one is refused too. `None` (no
    /// process TLS settings, as outside a host runtime) is mode `none`.
    ///
    /// # Errors
    /// [`ClusterError::InvalidConfig`] if `endpoint` is not a usable URI, is
    /// refused under `native`, or its TLS config cannot be built. That is the
    /// only failure mode there is: everything after it is lazy.
    pub fn connect_lazy(
        endpoint: &str,
        internal_token_provider: Option<&InternalTokenProvider>,
        client_tls: Option<&ClientTlsContext>,
    ) -> Result<Self, ClusterError> {
        Self::fixed(
            endpoint,
            internal_token_provider,
            &AddressTls::process_default(client_tls),
        )
    }

    /// [`Self::connect_lazy`] with the wiring's own TLS rules.
    ///
    /// # Errors
    /// See [`Self::connect_lazy`]; also a plaintext `endpoint` when `tls`
    /// requires TLS.
    pub(crate) fn fixed(
        endpoint: &str,
        internal_token_provider: Option<&InternalTokenProvider>,
        tls: &AddressTls,
    ) -> Result<Self, ClusterError> {
        let channel = InterceptedService::new(
            lazy_channel(endpoint, tls)?,
            credential_interceptor(internal_token_provider),
        );
        Ok(Self::over(ClusterChannel(Route::Fixed(channel))))
    }

    /// Builds a client that asks `resolver` for the cluster address on every RPC.
    ///
    /// `service` is the gRPC service name the address is looked up under; every
    /// cluster service is served by the same process. `tls` is checked for each
    /// address the resolver returns, when its channel is built: a refused
    /// address fails the RPC with nothing sent. Construction performs no I/O
    /// and needs no Tokio reactor: channels are built on the first RPC to each
    /// address. See the [module docs](self).
    pub(crate) fn resolving(
        resolver: Arc<dyn EndpointResolver>,
        service: &str,
        internal_token_provider: Option<&InternalTokenProvider>,
        tls: AddressTls,
    ) -> Self {
        let resolving = ResolvingChannel {
            resolver,
            target: ResolveTarget::grpc(crate::wiring::CLUSTER_GEAR, service),
            tls,
            interceptor: credential_interceptor(internal_token_provider),
            channels: Mutex::new(Vec::new()),
            last_invalidated: Mutex::new(None),
        };
        Self::over(ClusterChannel(Route::Resolving(Arc::new(resolving))))
    }

    fn over(channel: ClusterChannel) -> Self {
        Self {
            channel,
            descriptors: Arc::new(DescriptorCache::new()),
        }
    }

    /// The cache stub.
    pub(crate) fn cache_stub(&self) -> CacheStub {
        CacheStub::new(self.channel.clone())
    }

    /// The lock stub.
    pub(crate) fn lock_stub(&self) -> LockStub {
        LockStub::new(self.channel.clone())
    }

    /// The leader-election stub.
    pub(crate) fn leader_stub(&self) -> LeaderStub {
        LeaderStub::new(self.channel.clone())
    }

    /// The profile stub, which only [`descriptor`](Self::descriptor) uses.
    fn profile_stub(&self) -> ProfileStub {
        ProfileStub::new(self.channel.clone())
    }

    /// Fetches the whole bound-profile set and refreshes the cache (§5.5).
    ///
    /// The **whole** set, never the one profile asked for: a client resolving one
    /// profile almost always resolves its siblings too, the response is a handful
    /// of small messages, and populating wholesale is what lets the cache drop a
    /// profile the server no longer binds (§5.6 phase C).
    ///
    /// # Errors
    /// Whatever the RPC reports, decoded through the one codec.
    async fn fetch_all_descriptors(&self) -> Result<(), ClusterError> {
        let request = stubs::profile::DescribeProfilesRequest::from(DescribeProfilesRequest {
            profiles: Vec::new(),
        });
        let response = self
            .profile_stub()
            .describe_profiles(request)
            .await
            .map_err(|status| crate::convert::from_status(&status))?;
        let described = decode::<DescribeProfilesResponse, _>(response.into_inner())?;
        self.descriptors
            .populate(described.generation, described.profiles);
        Ok(())
    }
}

/// Decodes a proto response into its DTO, fallibly.
///
/// The fallible decode is the only `Proto -> Rust` path a `via_string`-bearing
/// DTO has: a malformed wire string would otherwise let a peer take a consumer's
/// process down with one bad response, so `#[derive(ProtoBridge)]` emits no
/// infallible `From<Proto>` for such a type. The generated client makes the same
/// choice for the same reason.
pub(crate) fn decode<D, P>(proto: P) -> Result<D, ClusterError>
where
    D: toolkit_contract::grpc_repr::TryFromProto<P>,
{
    D::try_from_proto_wire(proto).map_err(|err| ClusterError::Provider {
        kind: crate::error::ProviderErrorKind::Other,
        message: format!("cluster returned an undecodable response: {err}"),
    })
}

#[async_trait]
impl ClusterClient for RemoteClusterClient {
    /// Sync and pure: an `Arc` clone, a stub clone and an interned name. Nothing
    /// is validated here and nothing is fetched — a profile the server does not
    /// bind produces a handle whose first call reports `ProfileNotBound`, which is
    /// the same answer a bound-then-removed profile gives (§5.6).
    fn cache_backend(&self, profile: &str) -> Result<Arc<dyn ClusterCacheBackend>, ClusterError> {
        Ok(Arc::new(RemoteCacheBackend::new(
            self.cache_stub(),
            profile,
            Arc::clone(&self.descriptors),
        )))
    }

    fn lock_backend(&self, profile: &str) -> Result<Arc<dyn DistributedLockBackend>, ClusterError> {
        Ok(Arc::new(RemoteLockBackend::new(
            self.lock_stub(),
            profile,
            Arc::clone(&self.descriptors),
        )))
    }

    fn leader_election_backend(
        &self,
        profile: &str,
    ) -> Result<Arc<dyn LeaderElectionBackend>, ClusterError> {
        Ok(Arc::new(RemoteLeaderElectionBackend::new(
            self.leader_stub(),
            profile,
            Arc::clone(&self.descriptors),
        )))
    }

    /// Re-reads the whole bound set, replacing the cache **only** once the answer
    /// is in hand.
    ///
    /// The readiness contributor's only lever on a cache that is otherwise never
    /// re-read (see the trait's docs), and it bypasses `descriptor()`'s cache
    /// short-circuit by calling the fetch directly — which is the entirety of what
    /// this method has to do. It must not empty the cache first: the sync
    /// accessors on every live handle read it, so a cleared cache makes
    /// `consistency()`, `features()` and `provider_name()` answer with the
    /// fail-safe reading of a profile that is working perfectly well. ADR-011
    /// accepts that answer only before the first descriptor lands, where no
    /// consumer respecting `/readyz` can observe it; a poll on a pod already in
    /// rotation is exactly where it can. `populate` replaces the set wholesale, so
    /// a successful fetch needs no clearing and a failed one must leave the last
    /// good answers standing.
    ///
    /// # Errors
    /// [`ClusterError::Provider`] when the fetch fails. The cache is untouched in
    /// that case.
    async fn refresh_descriptors(&self) -> Result<(), ClusterError> {
        self.fetch_all_descriptors().await
    }

    /// The profile's descriptor, from the cache or from one `DescribeProfiles`.
    ///
    /// The sole `async` member of the trait and the only thing `resolve()` awaits
    /// — on a bounded timeout, never on cluster becoming reachable (§4.7.1,
    /// invariant I6). The bound is `K4`'s to apply; this method's obligation is
    /// to make at most one round trip and to be cheap thereafter.
    ///
    /// A cache miss after a successful fetch is [`ClusterError::ProfileNotBound`]:
    /// the server answered with its whole bound set and this profile was not in
    /// it. That is the same verdict the local client gives for the same reason,
    /// and it needs no new variant (invariant I3).
    ///
    /// # Errors
    /// [`ClusterError::ProfileNotBound`] when the server does not bind `profile`,
    /// or [`ClusterError::Provider`] when the fetch fails.
    async fn descriptor(&self, profile: &str) -> Result<ProfileDescriptor, ClusterError> {
        if let Some(cached) = self.descriptors.get(profile) {
            return Ok(cached);
        }
        self.fetch_all_descriptors().await?;
        self.descriptors
            .get(profile)
            .ok_or_else(|| ClusterError::ProfileNotBound {
                // Wire-facing: look the requested name up, never promote it.
                profile: intern_existing(profile).unwrap_or(UNKNOWN_PROFILE),
            })
    }
}

#[cfg(test)]
#[path = "remote_tests.rs"]
mod remote_tests;
