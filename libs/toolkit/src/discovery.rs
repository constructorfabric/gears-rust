//! Consumer-side discovery wiring for eventual readiness.
//!
//! Bridges the service [`DirectoryClient`](crate::DirectoryClient) into the
//! contract layer's [`EndpointResolver`], and carries the
//! [`ConsumerRegistration`]s emitted by `#[toolkit::consumes]` that the
//! runtime replays at startup, each right before its owner's `init`.
//!
//! Unconditional: consuming another gear over a discovered REST transport is
//! the normal case, and `#[toolkit::consumes]` emits its registration
//! unconditionally too. Putting this behind a feature only created a way to
//! build a gear whose declared dependencies were silently never wired.

use std::sync::Arc;

use async_trait::async_trait;

use cf_system_sdks::directory::{DirectoryInvalidArgument, DirectoryNotFound};

use crate::DirectoryClient;
use crate::client_hub::ClientHub;

/// Re-export so the `#[toolkit::consumes]`-generated wire fn can name the
/// resolver type as `toolkit::discovery::EndpointResolver` without the consuming
/// gear crate needing a direct `toolkit-contract` dependency.
pub use toolkit_contract::runtime::client_options::{
    Binding, ClientOptions, ClientOptionsError, ConsumedClient, NoClientOptions,
};
pub use toolkit_contract::runtime::resolving::{EndpointResolver, ResolveError, ResolveTarget};
pub use toolkit_contract::wiring::RemoteTransport;

/// Adapts the service [`DirectoryClient`] into the contract-layer
/// [`EndpointResolver`] consumed by `DirectoryResolvingClient`.
///
/// Keeps `toolkit-contract` free of a dependency on the directory SDK: the
/// adapter lives here in `toolkit`, which already owns `DirectoryClient`.
///
/// Successful resolutions are memoized for a short TTL ([`Self::TTL`]) so a
/// per-call resolving client does not incur a directory round-trip on every
/// business call (the `OoP` directory is a network hop). Only `Ok(Some(uri))` is
/// cached; `Ok(None)` / `Err` always re-resolve. The TTL is deliberately short
/// so endpoint churn self-heals within ~TTL, and an endpoint failure seen by a
/// client drops the entry at once ([`EndpointResolver::invalidate`]).
///
/// REST endpoints are looked up by gear name, gRPC endpoints by service name
/// (`resolve_grpc_service`); the two are cached apart.
pub struct DirectoryEndpointResolver {
    client: Arc<dyn DirectoryClient>,
    cache: parking_lot::Mutex<std::collections::HashMap<String, (String, std::time::Instant)>>,
}

impl DirectoryEndpointResolver {
    /// Memoization window for successful resolutions.
    ///
    /// Public because it bounds observable behaviour: a provider that moves is
    /// followed within roughly this window, or at the next call after a client
    /// saw the old endpoint fail.
    pub const TTL: std::time::Duration = std::time::Duration::from_millis(1500);

    /// Wrap a [`DirectoryClient`] with a short-TTL resolution cache.
    #[must_use]
    pub fn new(client: Arc<dyn DirectoryClient>) -> Self {
        Self {
            client,
            cache: parking_lot::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn cached(&self, key: &str) -> Option<String> {
        self.cache
            .lock()
            .get(key)
            .filter(|(_, at)| at.elapsed() < Self::TTL)
            .map(|(uri, _)| uri.clone())
    }

    fn store(&self, key: &str, uri: &str) {
        self.cache
            .lock()
            .insert(key.to_owned(), (uri.to_owned(), std::time::Instant::now()));
    }

    fn cache_key(target: &ResolveTarget) -> String {
        match target {
            ResolveTarget::Grpc { service, .. } => format!("grpc:{service}"),
            // `ResolveTarget` is non-exhaustive; anything else is keyed by gear.
            other => format!("rest:{}", other.gear()),
        }
    }

    /// Look `name` up through `lookup`, memoizing a hit under `key`. `name`
    /// is the gear or service name, for errors and logs.
    async fn resolve_cached<F, Fut>(
        &self,
        key: &str,
        name: &str,
        lookup: F,
    ) -> Result<Option<String>, ResolveError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<crate::ServiceEndpoint>>,
    {
        // Fresh cache hit avoids the directory round-trip.
        if let Some(uri) = self.cached(key) {
            return Ok(Some(uri));
        }
        // Preserve the trait's `Ok(None)` (no live instance / not ready) vs
        // `Err` (directory backend unreachable) distinction so a real directory
        // outage surfaces at `warn` rather than being silently treated as
        // "provider not ready". The directory returns the typed
        // `DirectoryNotFound` sentinel for the not-found case; anything else is
        // a genuine backend/transport failure (relevant for the OoP gRPC
        // directory client).
        match lookup().await {
            Ok(ep) => {
                self.store(key, &ep.uri);
                Ok(Some(ep.uri))
            }
            Err(e) if e.downcast_ref::<DirectoryNotFound>().is_some() => Ok(None),
            Err(e) if e.downcast_ref::<DirectoryInvalidArgument>().is_some() => {
                // A malformed provider name is a permanent configuration error,
                // not a transient outage: re-resolving can never succeed. Log
                // it distinctly from the generic backend-failure path (at
                // `error`, not the caller's transient `warn`) so the actionable
                // "fix your config" message is not mistaken for a directory
                // outage, and still return `Err` so the call fails.
                tracing::error!(
                    name,
                    error = %e,
                    "provider name permanently rejected by the directory (invalid \
                     argument); this is a static configuration error, not a directory \
                     outage, and will never resolve. Check the consumed gear or service name"
                );
                Err(ResolveError::new(name, e))
            }
            Err(e) => Err(ResolveError::new(name, e)),
        }
    }
}

#[async_trait]
impl EndpointResolver for DirectoryEndpointResolver {
    async fn resolve_endpoint(&self, gear: &str) -> Result<Option<String>, ResolveError> {
        let key = Self::cache_key(&ResolveTarget::rest(gear));
        self.resolve_cached(&key, gear, || self.client.resolve_rest_service(gear))
            .await
    }

    async fn resolve_grpc_endpoint(&self, service: &str) -> Result<Option<String>, ResolveError> {
        let key = Self::cache_key(&ResolveTarget::grpc("", service));
        self.resolve_cached(&key, service, || self.client.resolve_grpc_service(service))
            .await
    }

    fn invalidate(&self, target: &ResolveTarget) {
        self.cache.lock().remove(&Self::cache_key(target));
    }
}

/// An [`EndpointResolver`] that never resolves any gear (`Ok(None)` for every
/// lookup). Used by the proxy-wiring phase when no [`DirectoryClient`] is present
/// in the [`ClientHub`]: co-located (local) consumers still short-circuit and
/// wire successfully, while remote consumers register as *unresolved* readiness
/// gates (so `/readyz` correctly stays 503) rather than being silently skipped.
pub struct NullEndpointResolver;

#[async_trait]
impl EndpointResolver for NullEndpointResolver {
    async fn resolve_endpoint(&self, _gear: &str) -> Result<Option<String>, ResolveError> {
        Ok(None)
    }
}

/// An [`EndpointResolver`] that always resolves to a fixed endpoint — the
/// ADR-0004 static-endpoint override. It bypasses the service directory: a
/// consumer configured with `gears.<owner>.clients.consumes.<dep>.endpoint`
/// wires a resolving client whose endpoint is this constant. gRPC lookups get
/// `grpc_endpoint` when one is set, else the same endpoint.
pub struct StaticEndpointResolver {
    endpoint: String,
    grpc_endpoint: Option<String>,
}

impl StaticEndpointResolver {
    /// Wrap a fixed base endpoint URI.
    #[must_use]
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            grpc_endpoint: None,
        }
    }

    /// Resolve gRPC services to `endpoint` instead.
    #[must_use]
    pub fn with_grpc_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.grpc_endpoint = Some(endpoint.into());
        self
    }
}

#[async_trait]
impl EndpointResolver for StaticEndpointResolver {
    async fn resolve_endpoint(&self, _gear: &str) -> Result<Option<String>, ResolveError> {
        Ok(Some(self.endpoint.clone()))
    }

    async fn resolve_grpc_endpoint(&self, _service: &str) -> Result<Option<String>, ResolveError> {
        Ok(self.static_grpc_endpoint().map(str::to_owned))
    }

    fn static_grpc_endpoint(&self) -> Option<&str> {
        Some(self.grpc_endpoint.as_deref().unwrap_or(&self.endpoint))
    }
}

/// Static overrides for some transports, the directory for the rest. Built by
/// the proxy-wiring phase from `clients.consumes.<dep>.endpoint` /
/// `grpc_endpoint`.
pub(crate) struct OverrideResolver {
    /// Fixed REST endpoint, from `endpoint`.
    pub(crate) rest: Option<String>,
    /// Fixed gRPC endpoint, from `grpc_endpoint`, else `endpoint`.
    pub(crate) grpc: Option<String>,
    /// Resolves a transport that has no override.
    pub(crate) fallback: Arc<dyn EndpointResolver>,
}

#[async_trait]
impl EndpointResolver for OverrideResolver {
    async fn resolve_endpoint(&self, gear: &str) -> Result<Option<String>, ResolveError> {
        match &self.rest {
            Some(uri) => Ok(Some(uri.clone())),
            None => self.fallback.resolve_endpoint(gear).await,
        }
    }

    async fn resolve_grpc_endpoint(&self, service: &str) -> Result<Option<String>, ResolveError> {
        match &self.grpc {
            Some(uri) => Ok(Some(uri.clone())),
            None => self.fallback.resolve_grpc_endpoint(service).await,
        }
    }

    fn invalidate(&self, target: &ResolveTarget) {
        self.fallback.invalidate(target);
    }

    /// The gRPC override, else whatever the fallback pins (a directory: none).
    fn static_grpc_endpoint(&self) -> Option<&str> {
        self.grpc
            .as_deref()
            .or_else(|| self.fallback.static_grpc_endpoint())
    }
}

/// Outcome of a [`ConsumerRegistration::wire`] call: whether the dependency was
/// satisfied by a co-located compile-time impl (no directory dependency) or by
/// a directory-resolving client that still needs endpoint resolution.
///
/// The runtime uses this to gate readiness: `Local` deps are readiness-resolved
/// immediately (no `/readyz` gating, no probe loop), while remote deps gate
/// readiness until the directory resolves what the client will call (ADR-0007).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum WireOutcome {
    /// A compile-time (in-process) impl was already registered — it won the
    /// `hub.try_get_local` short-circuit; no remote binding was created.
    Local,
    /// A directory-resolving REST client was registered; readiness waits for
    /// the provider gear's REST endpoint.
    Remote,
    /// A directory-resolving gRPC client was registered; readiness waits for
    /// the directory to resolve `service`.
    RemoteGrpc {
        /// Fully qualified gRPC service name (`package.Service`).
        service: &'static str,
    },
    /// The provider gear is in the process and set
    /// `clients.provides.<contract>.transport`, which registered one
    /// process-wide remote client for the contract
    /// ([`ClientHub::register_provided_proxy`]). The consumer uses it and built
    /// no client of its own. That client has the static `endpoint` of the
    /// provider's entry, so readiness does not wait for discovery.
    Provided,
}

/// A consumer→provider contract wiring, registered by `#[toolkit::consumes]`
/// via `inventory::submit!` and replayed by the runtime's proxy-wiring phase.
///
/// It is also a start-up ordering edge: when both `owner_gear` and `dep_gear`
/// are gears of this process, the registry starts `dep_gear` first
/// ([`GearRegistry::discover_and_build`] adds every linked registration). An
/// absent provider, or an owner that is not a gear (cluster-sdk's
/// registration), adds no edge.
///
/// [`GearRegistry::discover_and_build`]: crate::registry::GearRegistry::discover_and_build
///
/// The runtime wires it right before its owner's `init`, so the owner finds the
/// client in its hub view there (contract-binding ADR-0004, amendment of
/// 2026-12-13). Exceptions: an application owner of a system provider is wired
/// after the system group's `init`; the GTS registry clients before the
/// publication barrier; a registration whose owner is not a gear here right
/// after its provider's `init` or, with the provider absent, once a directory
/// client is guaranteed.
///
/// `wire` is a non-capturing `fn` (the provider gear name is inlined into the
/// generated body). It must:
///   1. short-circuit returning [`WireOutcome::Local`] if a compile-time (local)
///      impl is already registered (`hub.try_get_local::<dyn Trait>().is_some()`),
///      so in-process providers win, and [`WireOutcome::Provided`] if the
///      provider registered a process-wide client through `clients.provides`
///      ([`ClientHub::has_provided_proxy`]);
///   2. otherwise register a directory-resolving client under the contract
///      trait via [`ClientHub::register_remote_proxy`] (using the supplied
///      [`EndpointResolver`]) and return [`WireOutcome::Remote`] for REST or
///      [`WireOutcome::RemoteGrpc`] for gRPC.
///
/// The runtime passes the owner gear's view ([`ClientHub::for_gear`]) when
/// `owner_gear` is a gear in this process, so each consumer gets its own proxy
/// built from its own `clients.consumes.<dep>` settings; otherwise it passes the
/// process-wide hub.
///
/// Step 1 must use `try_get_local`, not `try_get`: `try_get` also returns a
/// process-wide proxy, and reporting that as `Local` would mark the dependency
/// readiness-resolved — flipping `/readyz` to 200 while the provider is still
/// absent.
pub struct ConsumerRegistration {
    /// Gear that declares the dependency (diagnostics, config key, ordering).
    pub owner_gear: &'static str,
    /// Provider gear name the contract resolves against (diagnostics,
    /// readiness, ordering).
    pub dep_gear: &'static str,
    /// Wiring action: register the client into the hub; reports whether the
    /// dependency was satisfied locally or bound to a remote client. See
    /// [`WireFn`] for the argument roles.
    pub wire: WireFn,
}

/// The wiring function pointer emitted by `#[toolkit::consumes]`: registers the
/// client into the given `ClientHub` view from a [`WireInput`]. Aliased to keep
/// the fn-pointer type readable.
///
/// The hub stays a separate argument: it is where the client goes, the input is
/// what it is built from.
pub type WireFn = fn(&ClientHub, WireInput) -> anyhow::Result<WireOutcome>;

/// Log that `owner_gear`'s non-empty `<config_path>.options` are ignored: the
/// hub has no owning gear, so its one process-wide proxy for `contract` from
/// `dep_gear` was already built from another consumer's options. Called by the
/// `#[toolkit::consumes]` and `gts_publication` wire fns.
#[doc(hidden)]
pub fn warn_options_ignored_by_shared_proxy(
    owner_gear: &str,
    contract: &str,
    dep_gear: &str,
    config_path: &str,
) {
    tracing::warn!(
        gear = owner_gear,
        contract,
        dep = dep_gear,
        path = %format_args!("{config_path}.options"),
        "the client options are ignored: the process-wide client for this contract was \
         already built from another consumer's options"
    );
}

/// What a [`WireFn`] builds its client from (contract-binding ADR-0004,
/// amendment of 2026-12-13).
///
/// `#[non_exhaustive]` so that fields can be added without changing [`WireFn`]
/// again: read the fields, and build one outside `toolkit` with [`Self::new`]
/// and the `with_*` setters.
#[derive(Clone)]
#[non_exhaustive]
pub struct WireInput {
    /// Resolves the provider's address per call: the directory, with the
    /// consumer's static `endpoint` / `grpc_endpoint` as overrides.
    pub resolver: Arc<dyn EndpointResolver>,
    /// Transport knobs from `clients.consumes.<dep>` over `clients.defaults`,
    /// carrying the process's platform-plane credential source.
    pub tuning: toolkit_contract::wiring::ClientTuning,
    /// The SDK-owned client options of the entry
    /// (`clients.consumes.<dep>.options`), unparsed; `None` when the entry
    /// has none. A `#[toolkit::consumes]` wire fn hands them to the resolving
    /// client's [`ConsumedClient`] impl, which parses and validates them for
    /// either binding.
    pub options: Option<serde_json::Value>,
    /// Config path of the consumer's entry,
    /// `gears.<owner>.clients.consumes.<dep>`, for error messages. `None` when
    /// the caller wires without a config entry (direct calls, tests).
    pub config_path: Option<String>,
    /// Set by the wire fn's [`ClientOptions`] when a client reads
    /// [`Self::options`] ([`ClientOptions::with_read_flag`]). After start-up
    /// wiring the runtime warns for a non-empty `options` block no client of
    /// the dependency read: no `#[toolkit::consumes]` of it, or only clients
    /// without options.
    pub options_read: Arc<std::sync::atomic::AtomicBool>,
    /// The entry's `transport` (`clients.consumes.<dep>.transport`); `None`
    /// keeps the code's default. Read it through [`Self::select_transport`],
    /// which also reports whether the wire fn compiled it in.
    pub transport: Option<RemoteTransport>,
    /// Set by [`Self::select_transport`] when [`Self::transport`] is among the
    /// transports the wire fn compiled in. After start-up wiring the runtime
    /// fails for an entry whose `transport` no registration of the dependency
    /// compiled in (contract-binding ADR-0004, "Client entries").
    pub transport_compiled: Arc<std::sync::atomic::AtomicBool>,
}

impl WireInput {
    /// An input with no options and no config path.
    #[must_use]
    pub fn new(
        resolver: Arc<dyn EndpointResolver>,
        tuning: toolkit_contract::wiring::ClientTuning,
    ) -> Self {
        Self {
            resolver,
            tuning,
            options: None,
            config_path: None,
            options_read: Arc::default(),
            transport: None,
            transport_compiled: Arc::default(),
        }
    }

    /// Set the entry's transport.
    #[must_use]
    pub fn with_transport(mut self, transport: RemoteTransport) -> Self {
        self.transport = Some(transport);
        self
    }

    /// The transport a wire fn that compiled in `compiled` builds its client
    /// over: the entry's [`Self::transport`] when it is among them, else
    /// `default` (the code's `transport =`, itself one of `compiled`).
    ///
    /// Call it for either binding, before the local short-circuit: it records
    /// in [`Self::transport_compiled`] that the entry's transport is compiled
    /// in. A contract that compiled in one transport keeps it when the entry
    /// asks for another; the entry then applies to the dependency's other
    /// contracts, and start-up fails only when none of them compiled it in.
    #[must_use]
    pub fn select_transport(
        &self,
        compiled: &[RemoteTransport],
        default: RemoteTransport,
    ) -> RemoteTransport {
        self.report_compiled(compiled);
        match self.transport {
            Some(wanted) if compiled.contains(&wanted) => wanted,
            _ => default,
        }
    }

    /// Record, for the start-up check of the entry's [`Self::transport`],
    /// that the wire fn compiled in `compiled`, without picking one: for a
    /// hand-written wire fn whose client has one fixed transport.
    pub fn report_compiled(&self, compiled: &[RemoteTransport]) {
        if self.transport.is_some_and(|t| compiled.contains(&t)) {
            self.transport_compiled
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Set the SDK-owned client options.
    #[must_use]
    pub fn with_options(mut self, options: serde_json::Value) -> Self {
        self.options = Some(options);
        self
    }

    /// Set the config path of the consumer's entry.
    #[must_use]
    pub fn with_config_path(mut self, path: impl Into<String>) -> Self {
        self.config_path = Some(path.into());
        self
    }
}

impl std::fmt::Debug for WireInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WireInput")
            .field("tuning", &self.tuning)
            .field("options", &self.options)
            .field("config_path", &self.config_path)
            .field("transport", &self.transport)
            .finish_non_exhaustive()
    }
}

inventory::collect!(ConsumerRegistration);

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use cf_system_sdks::directory::{RegisterInstanceInfo, ServiceEndpoint, ServiceInstanceInfo};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Counts `resolve_rest_service` / `resolve_grpc_service` calls; all other
    /// methods are unused here.
    struct CountingDirectory {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl DirectoryClient for CountingDirectory {
        async fn resolve_grpc_service(&self, service: &str) -> anyhow::Result<ServiceEndpoint> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ServiceEndpoint::new(format!("http://grpc.local/{service}")))
        }
        async fn resolve_rest_service(&self, gear: &str) -> anyhow::Result<ServiceEndpoint> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ServiceEndpoint::new(format!("http://{gear}.local")))
        }
        async fn list_instances(&self, _: &str) -> anyhow::Result<Vec<ServiceInstanceInfo>> {
            unimplemented!()
        }
        async fn list_all_instances(&self) -> anyhow::Result<Vec<ServiceInstanceInfo>> {
            unimplemented!()
        }
        async fn register_instance(&self, _: RegisterInstanceInfo) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn deregister_instance(&self, _: &str, _: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn send_heartbeat(&self, _: &str, _: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
    }

    #[tokio::test]
    async fn memoizes_successful_resolution_within_ttl() {
        let dir = Arc::new(CountingDirectory {
            calls: AtomicUsize::new(0),
        });
        let resolver = DirectoryEndpointResolver::new(dir.clone());

        for _ in 0..3 {
            let ep = resolver.resolve_endpoint("billing").await.unwrap();
            assert_eq!(ep.as_deref(), Some("http://billing.local"));
        }

        assert_eq!(
            dir.calls.load(Ordering::SeqCst),
            1,
            "successful resolution must be memoized within the TTL (one directory lookup)"
        );
    }

    #[tokio::test]
    async fn grpc_lookups_go_by_service_name_and_are_cached_apart() {
        let dir = Arc::new(CountingDirectory {
            calls: AtomicUsize::new(0),
        });
        let resolver = DirectoryEndpointResolver::new(dir.clone());

        let grpc = resolver
            .resolve_grpc_endpoint("billing.v1.BillingApi")
            .await
            .unwrap();
        assert_eq!(
            grpc.as_deref(),
            Some("http://grpc.local/billing.v1.BillingApi")
        );
        let rest = resolver.resolve_endpoint("billing").await.unwrap();
        assert_eq!(rest.as_deref(), Some("http://billing.local"));
        resolver
            .resolve_grpc_endpoint("billing.v1.BillingApi")
            .await
            .unwrap();

        assert_eq!(dir.calls.load(Ordering::SeqCst), 2, "one lookup per target");
    }

    #[tokio::test]
    async fn invalidate_drops_only_that_targets_answer() {
        let dir = Arc::new(CountingDirectory {
            calls: AtomicUsize::new(0),
        });
        let resolver = DirectoryEndpointResolver::new(dir.clone());
        resolver.resolve_endpoint("billing").await.unwrap();
        resolver
            .resolve_grpc_endpoint("billing.v1.BillingApi")
            .await
            .unwrap();

        resolver.invalidate(&ResolveTarget::grpc("billing", "billing.v1.BillingApi"));
        resolver.resolve_endpoint("billing").await.unwrap();
        resolver
            .resolve_grpc_endpoint("billing.v1.BillingApi")
            .await
            .unwrap();

        assert_eq!(
            dir.calls.load(Ordering::SeqCst),
            3,
            "only the gRPC answer was looked up again"
        );
    }

    /// A static override reports its gRPC address without a lookup; a
    /// directory, the null resolver and a REST-only override report none.
    #[test]
    fn static_grpc_endpoint_reports_only_a_fixed_grpc_address() {
        assert_eq!(
            StaticEndpointResolver::new("http://svc:8080").static_grpc_endpoint(),
            Some("http://svc:8080")
        );
        assert_eq!(
            StaticEndpointResolver::new("http://svc:8080")
                .with_grpc_endpoint("http://svc:50051")
                .static_grpc_endpoint(),
            Some("http://svc:50051")
        );
        assert_eq!(NullEndpointResolver.static_grpc_endpoint(), None);
        let counting = Arc::new(CountingDirectory {
            calls: AtomicUsize::new(0),
        });
        let dir: Arc<dyn DirectoryClient> = Arc::clone(&counting) as Arc<dyn DirectoryClient>;
        let directory: Arc<dyn EndpointResolver> = Arc::new(DirectoryEndpointResolver::new(dir));
        assert_eq!(directory.static_grpc_endpoint(), None);

        let rest_only = OverrideResolver {
            rest: Some("http://svc:8080".to_owned()),
            grpc: None,
            fallback: Arc::clone(&directory),
        };
        assert_eq!(rest_only.static_grpc_endpoint(), None);
        let grpc = OverrideResolver {
            rest: None,
            grpc: Some("http://svc:50051".to_owned()),
            fallback: directory,
        };
        assert_eq!(grpc.static_grpc_endpoint(), Some("http://svc:50051"));
        let over_static = OverrideResolver {
            rest: None,
            grpc: None,
            fallback: Arc::new(StaticEndpointResolver::new("http://fixed:50051")),
        };
        assert_eq!(
            over_static.static_grpc_endpoint(),
            Some("http://fixed:50051")
        );
        assert_eq!(
            counting.calls.load(Ordering::SeqCst),
            0,
            "reporting a fixed address never looks the directory up"
        );
    }

    #[tokio::test]
    async fn the_static_resolver_can_pin_grpc_apart() {
        let both = StaticEndpointResolver::new("http://svc:8080");
        let split =
            StaticEndpointResolver::new("http://svc:8080").with_grpc_endpoint("http://svc:50051");

        assert_eq!(
            both.resolve_grpc_endpoint("x.v1.X")
                .await
                .unwrap()
                .as_deref(),
            Some("http://svc:8080")
        );
        assert_eq!(
            split
                .resolve_grpc_endpoint("x.v1.X")
                .await
                .unwrap()
                .as_deref(),
            Some("http://svc:50051")
        );
        assert_eq!(
            split.resolve_endpoint("svc").await.unwrap().as_deref(),
            Some("http://svc:8080")
        );
    }

    #[tokio::test]
    async fn static_resolver_always_returns_fixed_endpoint() {
        let resolver = StaticEndpointResolver::new("http://localhost:8081");
        assert_eq!(
            resolver
                .resolve_endpoint("anything")
                .await
                .unwrap()
                .as_deref(),
            Some("http://localhost:8081")
        );
        assert_eq!(
            resolver.resolve_endpoint("other").await.unwrap().as_deref(),
            Some("http://localhost:8081")
        );
    }

    #[tokio::test]
    async fn null_resolver_never_resolves() {
        assert_eq!(
            NullEndpointResolver
                .resolve_endpoint("billing")
                .await
                .unwrap(),
            None
        );
    }

    /// Answers every lookup with a caller-chosen failure, so the resolver's
    /// two error branches can be told apart.
    struct FailingDirectory {
        make_error: fn(&str) -> anyhow::Error,
    }

    #[async_trait]
    impl DirectoryClient for FailingDirectory {
        async fn resolve_grpc_service(&self, _: &str) -> anyhow::Result<ServiceEndpoint> {
            unimplemented!()
        }
        async fn resolve_rest_service(&self, gear: &str) -> anyhow::Result<ServiceEndpoint> {
            Err((self.make_error)(gear))
        }
        async fn list_instances(&self, _: &str) -> anyhow::Result<Vec<ServiceInstanceInfo>> {
            unimplemented!()
        }
        async fn list_all_instances(&self) -> anyhow::Result<Vec<ServiceInstanceInfo>> {
            unimplemented!()
        }
        async fn register_instance(&self, _: RegisterInstanceInfo) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn deregister_instance(&self, _: &str, _: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn send_heartbeat(&self, _: &str, _: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
    }

    #[tokio::test]
    async fn not_found_sentinel_resolves_to_ok_none() {
        // "The provider has not registered yet" is a routine startup condition,
        // not a failure: it must come back as `Ok(None)` so the readiness probe
        // logs it at `debug` and the resolving client reports `Unresolved`
        // rather than warning on every call.
        let dir = Arc::new(FailingDirectory {
            make_error: |gear| DirectoryNotFound::new(format!("gear {gear}")).into(),
        });
        let resolver = DirectoryEndpointResolver::new(dir);

        assert_eq!(resolver.resolve_endpoint("billing").await.unwrap(), None);
    }

    #[tokio::test]
    async fn backend_failure_resolves_to_err() {
        // Anything that is not the sentinel is a genuine directory outage and
        // must stay an error, so a stuck 503 has a diagnostic trail.
        let dir = Arc::new(FailingDirectory {
            make_error: |_| anyhow::anyhow!("connection refused"),
        });
        let resolver = DirectoryEndpointResolver::new(dir);

        assert!(resolver.resolve_endpoint("billing").await.is_err());
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn invalid_argument_resolves_to_err_and_logs_config_error() {
        // A malformed provider name is a permanent configuration error, handled
        // by the dedicated arm. Unlike the not-found sentinel (`Ok(None)`), it
        // must stay an `Err` so the call fails rather than being treated as a
        // provider that is merely not ready yet. It must also be logged
        // distinctly at `error` (a static configuration error) so it is not
        // folded into the generic backend-failure path, which emits no log of
        // its own at the resolver.
        let dir = Arc::new(FailingDirectory {
            make_error: |gear| DirectoryInvalidArgument::new(format!("bad name {gear}")).into(),
        });
        let resolver = DirectoryEndpointResolver::new(dir);

        assert!(resolver.resolve_endpoint("Bad Name").await.is_err());

        logs_assert(|lines: &[&str]| {
            match lines
                .iter()
                .find(|line| line.contains("permanently rejected by the directory"))
            {
                Some(line) if line.contains("ERROR") => Ok(()),
                Some(_) => Err("invalid-argument arm logged at the wrong level".to_owned()),
                None => {
                    Err("invalid-argument arm must emit a distinct config-error log".to_owned())
                }
            }
        });
    }

    /// Mirrors the body `#[toolkit::consumes]` generates, so the wiring
    /// contract is exercised without going through `inventory` (which is
    /// link-time global and cannot hold two registrations built by a test).
    fn generated_wire_body<C>(hub: &ClientHub, proxy: Arc<C>) -> anyhow::Result<WireOutcome>
    where
        C: ?Sized + Send + Sync + 'static,
    {
        if hub.try_get_local::<C>().is_some() {
            return Ok(WireOutcome::Local);
        }
        if hub.has_remote_proxy::<C>() {
            if let Some(owner) = hub.owner() {
                anyhow::bail!("gear `{owner}` declares #[toolkit::consumes] more than once");
            }
            return Ok(WireOutcome::Remote);
        }
        hub.register_remote_proxy::<C>(proxy);
        Ok(WireOutcome::Remote)
    }

    trait Payments: Send + Sync {}
    struct PaymentsProxy;
    impl Payments for PaymentsProxy {}
    struct PaymentsLocal;
    impl Payments for PaymentsLocal {}

    #[test]
    fn two_consumers_of_one_contract_get_their_own_proxies() {
        // Two gears in one process consuming the same contract from the same
        // provider. Each must get its own proxy (built from its own wiring
        // settings), and neither may short-circuit to `Local`, which would mark
        // the dependency readiness-resolved with no provider up.
        let hub = ClientHub::new();
        let a = hub.for_gear("a");
        let b = hub.for_gear("b");

        let first = generated_wire_body::<dyn Payments>(&a, Arc::new(PaymentsProxy)).unwrap();
        let second = generated_wire_body::<dyn Payments>(&b, Arc::new(PaymentsProxy)).unwrap();

        assert_eq!(first, WireOutcome::Remote);
        assert_eq!(
            second,
            WireOutcome::Remote,
            "the second consumer must still gate readiness, not short-circuit to Local"
        );
        assert!(!Arc::ptr_eq(
            &a.get::<dyn Payments>().unwrap(),
            &b.get::<dyn Payments>().unwrap()
        ));
    }

    #[test]
    fn a_gear_consuming_one_contract_twice_is_an_error() {
        let hub = ClientHub::new();
        let a = hub.for_gear("a");

        generated_wire_body::<dyn Payments>(&a, Arc::new(PaymentsProxy)).unwrap();
        let err = generated_wire_body::<dyn Payments>(&a, Arc::new(PaymentsProxy)).unwrap_err();

        assert!(err.to_string().contains("more than once"), "{err}");
    }

    #[test]
    fn the_process_wide_hub_reuses_its_proxy() {
        // Registrations whose owner is not a gear here (cluster-sdk's) wire into
        // the plain hub and share one proxy.
        let hub = ClientHub::new();

        let first = generated_wire_body::<dyn Payments>(&hub, Arc::new(PaymentsProxy)).unwrap();
        let second = generated_wire_body::<dyn Payments>(&hub, Arc::new(PaymentsProxy)).unwrap();

        assert_eq!((first, second), (WireOutcome::Remote, WireOutcome::Remote));
    }

    #[test]
    fn a_genuine_local_impl_still_wins() {
        // The short-circuit must keep working for its actual purpose: a
        // co-located provider registered during init means no HTTP hop and no
        // readiness gate.
        let hub = ClientHub::new();
        hub.register::<dyn Payments>(Arc::new(PaymentsLocal));

        let outcome = generated_wire_body::<dyn Payments>(&hub, Arc::new(PaymentsProxy)).unwrap();

        assert_eq!(outcome, WireOutcome::Local);
    }

    #[tokio::test]
    async fn typed_not_found_reaches_the_resolver_as_ok_none() {
        let dir = Arc::new(crate::directory::test_support::ManagerDirectoryClient::new(
            Arc::new(crate::runtime::GearManager::new()),
        ));
        let resolver = DirectoryEndpointResolver::new(dir);

        assert_eq!(
            resolver.resolve_endpoint("never-registered").await.unwrap(),
            None
        );
    }

    /// The entry's transport wins among the compiled ones and is reported as
    /// compiled in; a transport not compiled in, or none, keeps the default
    /// and reports nothing.
    #[test]
    fn select_transport_picks_among_the_compiled_transports() {
        use std::sync::atomic::Ordering;
        let input = |t: Option<RemoteTransport>| {
            let input = WireInput::new(
                Arc::new(NullEndpointResolver),
                toolkit_contract::wiring::ClientTuning::default(),
            );
            match t {
                Some(t) => input.with_transport(t),
                None => input,
            }
        };
        let both = [RemoteTransport::Rest, RemoteTransport::Grpc];

        let grpc = input(Some(RemoteTransport::Grpc));
        assert_eq!(
            grpc.select_transport(&both, RemoteTransport::Rest),
            RemoteTransport::Grpc
        );
        assert!(grpc.transport_compiled.load(Ordering::Relaxed));

        let rest_only = input(Some(RemoteTransport::Grpc));
        assert_eq!(
            rest_only.select_transport(&[RemoteTransport::Rest], RemoteTransport::Rest),
            RemoteTransport::Rest
        );
        assert!(!rest_only.transport_compiled.load(Ordering::Relaxed));

        let unset = input(None);
        assert_eq!(
            unset.select_transport(&both, RemoteTransport::Grpc),
            RemoteTransport::Grpc
        );
        assert!(!unset.transport_compiled.load(Ordering::Relaxed));
    }
}
