//! Consumer-side discovery wiring for eventual readiness.
//!
//! Bridges the service [`DirectoryClient`](crate::DirectoryClient) into the
//! contract layer's [`EndpointResolver`], and carries the
//! [`ConsumerRegistration`]s emitted by `#[toolkit::consumes]` that the
//! runtime's proxy-wiring phase replays at startup.
//!
//! Unconditional: consuming another gear over a discovered REST transport is
//! the normal case, and `#[toolkit::consumes]` emits its registration
//! unconditionally too. Putting this behind a feature only created a way to
//! build a gear whose declared dependencies were silently never wired.

use std::sync::Arc;

use async_trait::async_trait;

use cf_system_sdks::directory::{DirectoryInvalidArgument, DirectoryNotFound};

use toolkit_contract::runtime::resolving::ProviderWaitEnd;

use crate::DirectoryClient;
use crate::client_hub::ClientHub;

#[doc(hidden)]
pub use crate::client_entry::{ClientEntry, ClientProbe, PlainClient};
/// What a resolving client implements to read the `options` of its consumer's
/// `clients.consumes.<dep>` entry.
pub use toolkit_contract::runtime::client_options::{
    Binding, ClientOptions, ClientOptionsBlock, ClientOptionsError, ConsumedClient,
};
/// Re-export so the `#[toolkit::consumes]`-generated wire fn can name the
/// resolver type as `toolkit::discovery::EndpointResolver` without the consuming
/// gear crate needing a direct `toolkit-contract` dependency.
pub use toolkit_contract::runtime::resolving::{EndpointResolver, ResolveError, ResolveTarget};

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
            .filter(|(_, cutoff)| std::time::Instant::now() < *cutoff)
            .map(|(uri, _)| uri.clone())
    }

    fn store(&self, key: &str, endpoint: &crate::ServiceEndpoint) {
        let local_cutoff = std::time::Instant::now() + Self::TTL;
        let cutoff = endpoint
            .route_valid_until
            .map_or(local_cutoff, |limit| limit.min(local_cutoff));
        self.cache
            .lock()
            .insert(key.to_owned(), (endpoint.uri.clone(), cutoff));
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
            Ok(ep)
                if ep
                    .route_valid_until
                    .is_some_and(|cutoff| std::time::Instant::now() >= cutoff) =>
            {
                Ok(None)
            }
            Ok(ep) => {
                self.store(key, &ep);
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

    /// Only for an `async` call through a [bound](ClientHub::bind) client within
    /// [`with_binding_deadline`](crate::binding::with_binding_deadline), whose
    /// deadline also ends the wait.
    fn awaits_provider(&self) -> Option<ProviderWaitEnd> {
        crate::binding::provider_wait()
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

    fn static_rest_endpoint(&self) -> Option<&str> {
        Some(&self.endpoint)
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

    /// The REST override, else whatever the fallback pins (a directory: none).
    fn static_rest_endpoint(&self) -> Option<&str> {
        self.rest
            .as_deref()
            .or_else(|| self.fallback.static_rest_endpoint())
    }

    /// Only the fallback can report a provider absent.
    fn awaits_provider(&self) -> Option<ProviderWaitEnd> {
        self.fallback.awaits_provider()
    }

    /// The gRPC override, else whatever the fallback pins (a directory: none).
    fn static_grpc_endpoint(&self) -> Option<&str> {
        self.grpc
            .as_deref()
            .or_else(|| self.fallback.static_grpc_endpoint())
    }
}

/// Whether a REST resolving client requires TLS by its own default, whatever
/// the build and `tls.between_processes` (ADR-0013 "Exemptions").
///
/// Every client gets `false` from the blanket impl. A client whose transport
/// calls `ClientConfig::with_tls_required_by_default` declares an inherent
/// `pub const REQUIRES_TLS_BY_DEFAULT: bool = true`, which takes precedence
/// over this one. `#[toolkit::consumes]` reads the constant and passes it to
/// [`check_static_rest_endpoint`].
pub trait ClientTlsDefault {
    /// The client refuses plaintext, loopback included, unless `require_tls`
    /// is explicitly `false`.
    const REQUIRES_TLS_BY_DEFAULT: bool = false;
}

impl<T: ?Sized> ClientTlsDefault for T {}

/// Start-up check of the REST client that `owner` wires for `dep`, called by
/// the wire fn of `#[toolkit::consumes]`. When the client requires TLS by its
/// own default (`requires_tls`, see [`ClientTlsDefault`]) and `resolver` pins a
/// static endpoint, the endpoint must be one the client accepts: a static
/// endpoint counts as resolved for readiness, so otherwise the process would
/// report ready and fail every call. Any other client passes; its static
/// endpoint is covered by
/// [`check_client_tls`](crate::clients_config::check_client_tls).
///
/// # Errors
/// The client would refuse the endpoint. The message names the config path and
/// does not repeat the endpoint, which may carry credentials.
pub fn check_static_rest_endpoint(
    requires_tls: bool,
    owner: &str,
    dep: &str,
    resolver: &dyn EndpointResolver,
    tuning: &toolkit_contract::wiring::ClientTuning,
) -> anyhow::Result<()> {
    if !requires_tls {
        return Ok(());
    }
    let Some(endpoint) = resolver.static_rest_endpoint() else {
        return Ok(());
    };
    tuning
        .check_tls_required_endpoint(endpoint)
        .map_err(|e| anyhow::anyhow!("gears.{owner}.clients.consumes.{dep}.endpoint: {e}"))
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
}

/// A consumer→provider contract wiring, registered by `#[toolkit::consumes]`
/// via `inventory::submit!` and replayed by the runtime's proxy-wiring phase.
///
/// `wire` is a non-capturing `fn` (the provider gear name is inlined into the
/// generated body). It must:
///   1. short-circuit returning [`WireOutcome::Local`] if a compile-time (local)
///      impl is already registered (`hub.try_get_local::<dyn Trait>().is_some()`),
///      so in-process providers win;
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
    /// Gear that declares the dependency (diagnostics).
    pub owner_gear: &'static str,
    /// Provider gear name the contract resolves against (diagnostics).
    pub dep_gear: &'static str,
    /// Wiring action: register the client into the hub; reports whether the
    /// dependency was satisfied locally or bound to a remote client. See
    /// [`WireFn`] for the argument roles.
    pub wire: WireFn,
}

/// The wiring function pointer emitted by `#[toolkit::consumes]`: registers the
/// client into the `ClientHub` from an endpoint resolver and a prepared
/// [`ClientTuning`](toolkit_contract::wiring::ClientTuning) (the `clients.consumes`
/// knobs plus the process's platform-plane credential source). The hub view also
/// carries the entry's unparsed `options`, which the generated code hands to
/// [`ConsumedClient`]. Aliased to keep the fn-pointer type readable.
pub type WireFn = fn(
    &ClientHub,
    Arc<dyn EndpointResolver>,
    toolkit_contract::wiring::ClientTuning,
) -> anyhow::Result<WireOutcome>;

inventory::collect!(ConsumerRegistration);

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use cf_system_sdks::directory::{RegisterInstanceInfo, ServiceEndpoint, ServiceInstanceInfo};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use crate::binding::{BindingTarget, BoxedStream, install, with_binding_deadline};
    use futures_util::StreamExt as _;
    use futures_util::future::BoxFuture;
    use tokio::time::Instant;
    use toolkit_canonical_errors::CanonicalError;
    use toolkit_contract::runtime::config::ClientConfig;
    use toolkit_contract::runtime::resolving::DirectoryResolvingClient;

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
        async fn register_with_lease(
            &self,
            _: RegisterInstanceInfo,
        ) -> anyhow::Result<crate::directory::RegisterAck> {
            unimplemented!()
        }
        async fn deregister_instance(
            &self,
            _: &str,
            _: &str,
            _lease: crate::directory::RegistrationLease,
        ) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn heartbeat(
            &self,
            _: &str,
            _: &str,
            _lease: crate::directory::RegistrationLease,
            _reported: Option<crate::directory::ReportedState>,
        ) -> anyhow::Result<()> {
            unimplemented!()
        }
    }

    #[tokio::test]
    async fn refuses_cached_rest_and_grpc_endpoints_at_the_directory_cutoff() {
        let directory = Arc::new(CountingDirectory {
            calls: AtomicUsize::new(0),
        });
        let resolver = DirectoryEndpointResolver::new(directory.clone());
        let expired =
            ServiceEndpoint::new("http://stale").with_route_cutoff(Some(std::time::Instant::now()));
        resolver.store("rest:billing", &expired);
        resolver.store("grpc:billing.v1.BillingApi", &expired);

        assert_eq!(
            resolver
                .resolve_endpoint("billing")
                .await
                .unwrap()
                .as_deref(),
            Some("http://billing.local")
        );
        assert_eq!(
            resolver
                .resolve_grpc_endpoint("billing.v1.BillingApi")
                .await
                .unwrap()
                .as_deref(),
            Some("http://grpc.local/billing.v1.BillingApi")
        );
        assert_eq!(directory.calls.load(Ordering::SeqCst), 2);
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

    /// Only a fixed REST address is reported: not a gRPC-only override, a
    /// directory or the null resolver.
    #[test]
    fn static_rest_endpoint_reports_only_a_fixed_rest_address() {
        let pinned = |rest: Option<&str>, fallback: Arc<dyn EndpointResolver>| OverrideResolver {
            rest: rest.map(str::to_owned),
            grpc: Some("http://svc:50051".to_owned()),
            fallback,
        };
        let fixed = StaticEndpointResolver::new("http://svc:8080");
        assert_eq!(fixed.static_rest_endpoint(), Some("http://svc:8080"));
        assert_eq!(NullEndpointResolver.static_rest_endpoint(), None);
        let null: Arc<dyn EndpointResolver> = Arc::new(NullEndpointResolver);
        assert_eq!(
            pinned(Some("http://a:1"), Arc::clone(&null)).static_rest_endpoint(),
            Some("http://a:1")
        );
        assert_eq!(pinned(None, null).static_rest_endpoint(), None);
        assert_eq!(
            pinned(None, Arc::new(fixed)).static_rest_endpoint(),
            Some("http://svc:8080")
        );
    }

    /// A client's inherent constant wins over the blanket `false`, in the form
    /// `#[toolkit::consumes]` reads it.
    #[test]
    fn a_client_declares_its_own_tls_default() {
        struct Ordinary;
        struct Strict;
        impl Strict {
            const REQUIRES_TLS_BY_DEFAULT: bool = true;
        }
        let read = [
            <Ordinary>::REQUIRES_TLS_BY_DEFAULT,
            <Strict>::REQUIRES_TLS_BY_DEFAULT,
        ];
        assert_eq!(read, [false, true]);
    }

    /// Only a client that requires TLS by default is checked, only against a
    /// fixed endpoint; the refusal names the config path, not the endpoint.
    #[test]
    fn a_plaintext_static_endpoint_of_a_tls_only_client_is_refused() {
        let check = |requires_tls, resolver: &dyn EndpointResolver, require_tls| {
            let tuning = toolkit_contract::wiring::ClientTuning {
                require_tls,
                ..Default::default()
            };
            check_static_rest_endpoint(requires_tls, "orders", "authn", resolver, &tuning)
        };
        let plain = StaticEndpointResolver::new("http://user:s3cret@127.0.0.1:8080");
        let err = check(true, &plain, None).unwrap_err().to_string();
        assert!(
            err.starts_with(
                "gears.orders.clients.consumes.authn.endpoint: this client requires TLS"
            ),
            "{err}"
        );
        assert!(!err.contains("s3cret"), "{err}");

        check(false, &plain, None).unwrap();
        check(true, &plain, Some(false)).unwrap();
        check(true, &NullEndpointResolver, None).unwrap();
        check(
            true,
            &StaticEndpointResolver::new("https://authn:8443"),
            None,
        )
        .unwrap();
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
        async fn register_with_lease(
            &self,
            _: RegisterInstanceInfo,
        ) -> anyhow::Result<crate::directory::RegisterAck> {
            unimplemented!()
        }
        async fn deregister_instance(
            &self,
            _: &str,
            _: &str,
            _lease: crate::directory::RegistrationLease,
        ) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn heartbeat(
            &self,
            _: &str,
            _: &str,
            _lease: crate::directory::RegistrationLease,
            _reported: Option<crate::directory::ReportedState>,
        ) -> anyhow::Result<()> {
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

    /// Shorter than [`REGISTERED_AFTER`], which is shorter than [`DEADLINE`].
    const CLIENT_TIMEOUT: Duration = Duration::from_secs(2);
    const REGISTERED_AFTER: Duration = Duration::from_secs(5);
    const DEADLINE: Duration = Duration::from_secs(20);

    /// The provider registers [`REGISTERED_AFTER`] the start.
    struct LateDirectory {
        start: Instant,
        calls: AtomicUsize,
    }

    impl LateDirectory {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                start: Instant::now(),
                calls: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl DirectoryClient for LateDirectory {
        async fn resolve_grpc_service(&self, service: &str) -> anyhow::Result<ServiceEndpoint> {
            self.resolve_rest_service(service).await
        }
        async fn resolve_rest_service(&self, name: &str) -> anyhow::Result<ServiceEndpoint> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.start.elapsed() < REGISTERED_AFTER {
                return Err(DirectoryNotFound::new(name.to_owned()).into());
            }
            Ok(ServiceEndpoint::new(format!("http://{name}.local")))
        }
        async fn list_instances(&self, _: &str) -> anyhow::Result<Vec<ServiceInstanceInfo>> {
            unimplemented!()
        }
        async fn list_all_instances(&self) -> anyhow::Result<Vec<ServiceInstanceInfo>> {
            unimplemented!()
        }
        async fn register_with_lease(
            &self,
            _: RegisterInstanceInfo,
        ) -> anyhow::Result<crate::directory::RegisterAck> {
            unimplemented!()
        }
        async fn deregister_instance(
            &self,
            _: &str,
            _: &str,
            _lease: crate::directory::RegistrationLease,
        ) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn heartbeat(
            &self,
            _: &str,
            _: &str,
            _lease: crate::directory::RegistrationLease,
            _reported: Option<crate::directory::ReportedState>,
        ) -> anyhow::Result<()> {
            unimplemented!()
        }
    }

    /// Answers with the address its client resolved.
    #[toolkit_contract::contract(gear = "billing", version = "v1")]
    trait AddressApi: Send + Sync {
        async fn address(&self) -> Result<String, CanonicalError>;
        #[streaming]
        fn addresses(&self) -> Result<String, CanonicalError>;
    }

    /// Resolves as the generated clients do, then takes `request` to answer.
    struct AddressProxy {
        inner: Arc<DirectoryResolvingClient<ClientConfig>>,
        request: Duration,
    }

    #[async_trait]
    impl AddressApi for AddressProxy {
        async fn address(&self) -> Result<String, CanonicalError> {
            let client = self.inner.resolved().await?;
            tokio::time::sleep(self.request).await;
            Ok(client.base_url.clone())
        }

        fn addresses(&self) -> BoxedStream<String, CanonicalError> {
            let inner = Arc::clone(&self.inner);
            Box::pin(futures_util::stream::once(async move {
                Ok(inner.resolved().await?.base_url.clone())
            }))
        }
    }

    /// The gear `orders`, whose proxy has [`CLIENT_TIMEOUT`] as its `timeout`.
    struct Orders {
        hub: ClientHub,
        /// From `get()`.
        eager: Arc<dyn AddressApi>,
        /// From `bind()`, to the same proxy.
        bound: Arc<dyn AddressApi>,
    }

    impl Orders {
        fn new(resolver: Arc<dyn EndpointResolver>, target: ResolveTarget) -> Self {
            Self::with_request(resolver, target, Duration::ZERO)
        }

        fn with_request(
            resolver: Arc<dyn EndpointResolver>,
            target: ResolveTarget,
            request: Duration,
        ) -> Self {
            let tuning = toolkit_contract::wiring::ClientTuning {
                timeout: Some(CLIENT_TIMEOUT),
                ..Default::default()
            };
            let inner = DirectoryResolvingClient::for_target(resolver, target, tuning, Ok);
            let hub = ClientHub::new();
            let view = hub.for_gear("orders");
            view.register_remote_proxy::<dyn AddressApi>(Arc::new(AddressProxy {
                inner: Arc::new(inner),
                request,
            }));
            install::<dyn AddressApi>(&view, None, BindingTarget::OwnProxy).unwrap();
            Self {
                eager: view.get().unwrap(),
                bound: view.bind().unwrap(),
                hub,
            }
        }

        /// A bound call that may wait for `limit`.
        async fn call_within(&self, limit: Duration) -> Result<String, CanonicalError> {
            within(limit, self.bound.address()).await
        }
    }

    async fn within(
        limit: Duration,
        call: impl Future<Output = Result<String, CanonicalError>>,
    ) -> Result<String, CanonicalError> {
        let cancel = tokio_util::sync::CancellationToken::new();
        with_binding_deadline(Instant::now() + limit, cancel, call).await
    }

    fn reason(err: &CanonicalError) -> &str {
        match err {
            CanonicalError::ServiceUnavailable { ctx, .. } => ctx.reason.as_deref().unwrap_or(""),
            _ => "",
        }
    }

    fn late(directory: &Arc<LateDirectory>) -> Arc<dyn EndpointResolver> {
        let client: Arc<dyn DirectoryClient> = Arc::clone(directory) as _;
        Arc::new(DirectoryEndpointResolver::new(client))
    }

    /// The binding deadline bounds the wait for the provider. The client
    /// timeout, which is shorter here, does not.
    #[tokio::test(start_paused = true)]
    async fn a_client_waits_for_a_late_provider_beyond_its_own_timeout() {
        let rest = || ResolveTarget::rest("billing");
        let grpc = || ResolveTarget::grpc("billing", "billing.v1.BillingApi");
        for (target, grpc_pinned, expected) in [
            (rest(), false, "http://billing.local"),
            (grpc(), false, "http://billing.v1.BillingApi.local"),
            // A static gRPC address leaves REST to the directory.
            (rest(), true, "http://billing.local"),
        ] {
            let directory = LateDirectory::new();
            let mut resolver = late(&directory);
            if grpc_pinned {
                resolver = Arc::new(OverrideResolver {
                    rest: None,
                    grpc: Some("http://pinned:50051".to_owned()),
                    fallback: resolver,
                });
            }

            // Without a deadline: one lookup and no wait.
            let orders = Orders::new(resolver, target);
            let early = orders.bound.address().await;
            assert!(early.is_err(), "{early:?}");
            assert_eq!(directory.start.elapsed(), Duration::ZERO);
            assert_eq!(directory.calls.swap(0, Ordering::SeqCst), 1);

            let found = orders.call_within(DEADLINE).await;
            assert_eq!(found.unwrap(), expected);
            let waited = directory.start.elapsed();
            assert!(waited < REGISTERED_AFTER + Duration::from_millis(500));
            let calls = directory.calls.load(Ordering::SeqCst);
            assert!((5..=50).contains(&calls), "{calls} lookups: not paced");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_wait_for_a_provider_ends_at_the_binding_deadline() {
        for limit in [CLIENT_TIMEOUT / 2, CLIENT_TIMEOUT * 2] {
            let directory = LateDirectory::new();
            let orders = Orders::new(late(&directory), ResolveTarget::rest("billing"));
            let err = orders.call_within(limit).await.unwrap_err();
            assert_eq!(reason(&err), "CALL_DEADLINE_OUTCOME_UNKNOWN");
            assert_eq!(directory.start.elapsed(), limit);
        }
    }

    /// The deadline alone lets nothing wait: a client from `get()`, a stream
    /// with an immediate open and a local target keep their single lookup.
    #[tokio::test(start_paused = true)]
    async fn only_an_async_call_through_a_bound_proxy_waits_for_a_provider() {
        type Call<'a> = BoxFuture<'a, Result<String, CanonicalError>>;
        let directory = LateDirectory::new();
        let orders = Orders::new(late(&directory), ResolveTarget::rest("billing"));
        // The same client as a local provider, for example one that calls on.
        let reports = orders.hub.for_gear("reports");
        let local = BindingTarget::Local("ledger");
        install::<dyn AddressApi>(&reports, None, local).unwrap();
        orders
            .hub
            .for_gear("ledger")
            .register::<dyn AddressApi>(Arc::clone(&orders.eager));
        let local = reports.bind::<dyn AddressApi>().unwrap();

        let first = |mut stream: BoxedStream<String, CanonicalError>| async move {
            stream.next().await.expect("one item")
        };
        let calls: [(&str, Call<'_>); 4] = [
            ("get()", orders.eager.address()),
            ("get() stream", Box::pin(first(orders.eager.addresses()))),
            ("bind() stream", Box::pin(first(orders.bound.addresses()))),
            ("local", local.address()),
        ];
        for (name, call) in calls {
            let err = within(DEADLINE, call).await.expect_err(name);
            assert_eq!(reason(&err), "", "{name}: {err:?}");
            assert_eq!(directory.start.elapsed(), Duration::ZERO, "{name}");
            assert_eq!(directory.calls.swap(0, Ordering::SeqCst), 1, "{name}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retirement_ends_the_wait_for_a_provider() {
        const RETIRED_AFTER: Duration = Duration::from_millis(1050);
        let retire: fn(ClientHub) -> Option<ClientHub> = |hub| {
            hub.retire_bindings();
            Some(hub)
        };
        for end in [retire, |hub| {
            drop(hub);
            None
        }] {
            let directory = LateDirectory::new();
            let Orders { hub, bound, eager } =
                Orders::new(late(&directory), ResolveTarget::rest("billing"));
            drop(eager);
            let call = tokio::spawn(async move { within(DEADLINE, bound.address()).await });
            tokio::time::sleep(RETIRED_AFTER / 2).await;
            // Any other change of the hub does not end it.
            hub.register::<str>(Arc::from("unrelated"));
            tokio::time::sleep(RETIRED_AFTER / 2).await;
            assert!(!call.is_finished());

            let hub = end(hub);
            let err = call.await.unwrap().unwrap_err();
            assert_eq!(reason(&err), "BINDING_EXPIRED", "{err:?}");
            assert_eq!(directory.start.elapsed(), RETIRED_AFTER, "not at once");
            let calls = directory.calls.load(Ordering::SeqCst);
            tokio::time::sleep(DEADLINE).await;
            assert_eq!(directory.calls.load(Ordering::SeqCst), calls);
            drop(hub);
        }
    }

    /// Once the address is known the call goes on, whether it waited or not.
    #[tokio::test(start_paused = true)]
    async fn a_call_already_sent_outlives_retirement() {
        const REQUEST: Duration = Duration::from_secs(10);
        for registered in [false, true] {
            let directory = LateDirectory::new();
            if registered {
                tokio::time::sleep(REGISTERED_AFTER).await;
            }
            let target = ResolveTarget::rest("billing");
            let orders = Orders::with_request(late(&directory), target, REQUEST);
            let (answer, ()) = tokio::join!(orders.call_within(DEADLINE), async {
                tokio::time::sleep(REGISTERED_AFTER + Duration::from_secs(1)).await;
                orders.hub.retire_bindings();
            });
            assert_eq!(answer.unwrap(), "http://billing.local", "{registered}");
            let err = orders.call_within(DEADLINE).await.unwrap_err();
            assert_eq!(reason(&err), "BINDING_EXPIRED");
        }
    }

    /// Only absence is waited out.
    #[tokio::test(start_paused = true)]
    async fn a_directory_failure_ends_the_wait_at_once() {
        let resolver = Arc::new(DirectoryEndpointResolver::new(Arc::new(FailingDirectory {
            make_error: |_| anyhow::anyhow!("connection refused"),
        })));
        let orders = Orders::new(resolver, ResolveTarget::rest("billing"));
        let start = Instant::now();
        let err = orders.call_within(DEADLINE).await.unwrap_err();
        assert_eq!(reason(&err), "", "{err:?}");
        assert_eq!(start.elapsed(), Duration::ZERO);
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
}
