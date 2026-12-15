//! Cluster's hand-written `ConsumerRegistration` — how a deployed consumer finds
//! the cluster gear (DESIGN.md).
//!
//! The SDK submits one inventory registration on behalf of the gears that link
//! it with the `grpc-client` feature. Its owner, `cluster-sdk`, is not a gear,
//! so the host wires it into the process-wide hub (contract-binding ADR-0004,
//! amendment of 2026-12-13): right after cluster's `init` when cluster runs in
//! the process, because cluster registers its local client there; otherwise
//! once a directory client is guaranteed, which is after the system group's
//! `init` in normal startup and before any `init` in out-of-process startup.
//! Facade resolution uses the client visible to the caller and can also invoke
//! DNS registration if wiring leaves the hub empty.
//!
//! # Where a local client must come from
//!
//! The wiring decision is made once, at the point above, and is final. A local
//! `dyn ClusterClient` is seen only if it is in the hub by then: registered
//! before startup (a composition's client, `ClientRegistration`), or by the
//! `cluster` gear in its `init`. A local client that another gear registers in
//! its own `init` comes too late when cluster is not in the process: the
//! wiring has already registered a remote proxy (or failed, with no address
//! source, before that gear's `init` runs). With the proxy in place, the later
//! local client still wins every lookup (local before proxy), but without a
//! static address the `cluster` dependency stays a readiness target that the
//! directory has to resolve. `wiring_tests.rs` pins both outcomes.
//!
//! # Why the SDK submits its own registration
//!
//! The generated gRPC consumer resolves a service through the directory and
//! applies a per-call deadline. Cluster shares one channel across its four
//! services and supports calls without a deadline, including server-side lock
//! waits and watches. Its synchronous closure uses the same transport-agnostic
//! inventory mechanism and builds its own client from a static address, the
//! Kubernetes DNS convention or the service directory.
//!
//! # Client selection and host addressing
//!
//! The wire function takes the first source that applies (DESIGN.md §3.17.4):
//!
//! 1. A local client (the cluster gear in this process, or a composition's local
//!    registration) yields `WireOutcome::Local`.
//! 2. Any other visible client, such as a composition's remote proxy or a root
//!    proxy inherited by an owner view, yields `WireOutcome::RemoteGrpc` for
//!    `cluster.profile.v1.ClusterProfileApi`. The composition chose its address
//!    and credentials. Both early returns skip client construction and
//!    descriptor prefetch.
//! 3. A static address, `gears.cluster-sdk.clients.consumes.cluster.grpc_endpoint`
//!    or else `endpoint`, yields a client pinned to it and `RemoteGrpc`. The host
//!    marks the dependency's addressing resolved without a probe.
//! 4. `POD_NAMESPACE` yields the Kubernetes DNS client from [`derive_endpoint`]
//!    and the legacy `WireOutcome::Remote`, exactly as before static and
//!    directory addressing existed. The host applies its REST addressing rules.
//! 5. A service directory in the hub yields a client that resolves
//!    `cluster.profile.v1.ClusterProfileApi` through the directory on every RPC,
//!    and `RemoteGrpc`. The host probes that service for readiness.
//! 6. Otherwise wiring fails with an error that names the static address keys
//!    and `POD_NAMESPACE`.
//!
//! The cluster client dials plaintext `http://` only, so steps 3 and 5 fail
//! wiring when `require_tls` is in effect for the registration (set, or the
//! FIPS default), as a generated client would refuse the address. Step 4 fails
//! only when `require_tls` is set to `true` explicitly: under the FIPS default
//! it keeps its earlier behaviour, so FIPS Kubernetes deployments that rely on
//! a mesh keep working.
//!
//! The host passes the static address inside the resolver, which reports it
//! through [`EndpointResolver::static_grpc_endpoint`] without a lookup.
//!
//! DNS comes before the directory so a Kubernetes deployment that sets no
//! address keeps the client and readiness behaviour it had. Whether the
//! directory already knows cluster at wiring time depends on start order, so it
//! cannot decide between the two.
//!
//! Wiring schedules descriptor prefetch on a client it builds. Connection and
//! descriptor I/O are deferred.

use std::sync::Arc;

use toolkit::DirectoryClient;
use toolkit::client_hub::ClientHub;
use toolkit::discovery::{
    ConsumerRegistration, EndpointResolver, RemoteTransport, WireInput, WireOutcome,
};
use toolkit_contract::runtime::config::InternalTokenProvider;

use crate::client::ClusterClient;
use crate::client::remote::RemoteClusterClient;
use crate::error::ClusterError;
use crate::profile::registered_profiles;

/// The gear name cluster's Service is published under, and the first label of the
/// derived DNS name.
///
/// The same string as `#[toolkit::gear(name = "cluster")]` and as the `dep_gear`
/// below, because they are the same thing seen from three places: the registry
/// name, the readiness dependency, and the Kubernetes Service.
pub const CLUSTER_GEAR: &str = "cluster";

/// The port cluster's coordination plane is reached on, by convention.
///
/// The Kubernetes Service must expose this port for convention-derived
/// addresses. A deployment that changes the port sets a static address
/// ([`STATIC_ENDPOINT_KEYS`]) or supplies a client by composition.
///
/// It matches the platform's conventional gRPC port, which an operator
/// reading `grpc: { port: 50051 }` in the values file expects.
pub const CLUSTER_GRPC_PORT: u16 = 50051;

/// The gRPC service a resolved cluster address is looked up under, and the
/// service the host probes for readiness. Every cluster service is served by
/// the same process.
const PROFILE_SERVICE: &str = crate::grpc::stubs::profile::cluster_profile_api_server::SERVICE_NAME;

/// The configuration keys of a static cluster address. The owner segment is
/// `cluster-sdk`, the owner of this registration, whichever gear consumes
/// cluster.
pub const STATIC_ENDPOINT_KEYS: [&str; 2] = [
    "gears.cluster-sdk.clients.consumes.cluster.grpc_endpoint",
    "gears.cluster-sdk.clients.consumes.cluster.endpoint",
];

/// The downward-API variable the namespace is read from (§4.5 source 2).
///
/// The only environment input on this path, and it is the platform's own variable
/// rather than a cluster-specific one — which keeps it outside invariant
/// I9's prohibition on cluster-side client configuration.
pub const POD_NAMESPACE_ENV: &str = "POD_NAMESPACE";

/// Builds the endpoint of the deployed cluster gear from Kubernetes convention.
///
/// `http://cluster.{namespace}.svc.cluster.local:{CLUSTER_GRPC_PORT}`, with the
/// namespace from [`POD_NAMESPACE_ENV`].
///
/// # Why a missing namespace is an error rather than a default
///
/// Defaulting to `default` would build a *syntactically valid* endpoint pointing
/// at the wrong pod, and the symptom would be a connection failure at the first
/// coordination call — indistinguishable from cluster being down, and diagnosed
/// nowhere near the cause. A named error at wiring time says exactly what is
/// missing. This is the §4.7 permanent/transient split applied to configuration:
/// a missing deployment variable cannot fix itself.
///
/// # Errors
/// [`ClusterError::InvalidConfig`] naming [`POD_NAMESPACE_ENV`] when it is unset
/// or empty, or when the namespace is not a usable DNS label.
pub fn derive_endpoint() -> Result<String, ClusterError> {
    let namespace = std::env::var(POD_NAMESPACE_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| ClusterError::InvalidConfig {
            reason: format!(
                "cannot derive the cluster endpoint: {POD_NAMESPACE_ENV} is unset or empty. \
                 In Kubernetes it comes from the downward API"
            ),
        })?;

    // A namespace lands inside a DNS name, so a value carrying `/`, `:` or a dot
    // would silently produce a different host than intended. The cluster name rule
    // is the same character class a DNS label allows, minus `_`, and it is already
    // the rule every cluster identifier satisfies - reusing it keeps one rule.
    if !crate::profile::is_valid_cluster_name(&namespace) || namespace.contains('_') {
        return Err(ClusterError::InvalidConfig {
            reason: format!(
                "cannot derive the cluster endpoint: {POD_NAMESPACE_ENV}=`{namespace}` is not a \
                 DNS label"
            ),
        });
    }

    Ok(format!(
        "http://{CLUSTER_GEAR}.{namespace}.svc.cluster.local:{CLUSTER_GRPC_PORT}"
    ))
}

/// Reuses a visible cluster client or registers a lazy DNS proxy in the supplied hub.
///
/// Consumer wiring and facade binding share this helper so they use the same
/// endpoint convention. The SDK inventory registration uses the process-wide
/// hub when `cluster-sdk` is absent from the gear registry. Facade binding
/// passes the caller's hub view. That view sees the shared local implementation,
/// then its own proxy, then any root proxy.
///
/// The independent `try_get` guard lets either caller reuse all visible clients.
/// The lookup and insertion are separate operations. Concurrent misses can
/// each build a proxy.
///
/// `internal_token_provider` is the process's platform-plane credential source,
/// forwarded to [`RemoteClusterClient::connect_lazy`] so every outbound call
/// carries `X-ToolKit-Internal-Token`. `None` attaches nothing.
///
/// # Errors
/// [`ClusterError::InvalidConfig`] from [`derive_endpoint`], or from an endpoint
/// tonic cannot parse.
pub fn register_remote_client(
    hub: &ClientHub,
    internal_token_provider: Option<&InternalTokenProvider>,
) -> Result<Arc<dyn ClusterClient>, ClusterError> {
    if let Some(existing) = hub.try_get::<dyn ClusterClient>() {
        return Ok(existing);
    }
    let endpoint = derive_endpoint()?;
    let client: Arc<dyn ClusterClient> = Arc::new(RemoteClusterClient::connect_lazy(
        &endpoint,
        internal_token_provider,
    )?);
    tracing::info!(
        endpoint = %endpoint,
        "cluster: registered a remote client (derived from Kubernetes DNS convention)"
    );
    // Keep the local map separate so later wiring can report RemoteGrpc
    // for the visible proxy and still give a co-located implementation priority.
    hub.register_remote_proxy::<dyn ClusterClient>(Arc::clone(&client));
    Ok(client)
}

/// Schedules descriptor prefetch on the client returned by the wiring fallback.
///
/// The detached task reads the inventoried profiles to report ones that are
/// unbound or unavailable at startup. Without markers it calls
/// `descriptor("")` once on the returned client.
///
/// Binding has its own bounded descriptor lookup and the readiness contributor
/// checks recorded requirements independently. Prefetch supplies neither the
/// host's address decision nor a prerequisite for `start` or `resolve()`.
fn spawn_descriptor_prefetch(client: Arc<dyn ClusterClient>) {
    let expected = registered_profiles();
    tokio::spawn(async move {
        if expected.is_empty() {
            // Nothing declared `register_cluster_profile!`. Prefetch anyway - the
            // markers are a diagnostic aid, not the mechanism - but say so, since
            // in a real consumer it means the macro was forgotten.
            tracing::debug!(
                "cluster prefetch: no profile markers registered in this process; \
                 fetching the bound set anyway"
            );
        }
        for profile in &expected {
            match client.descriptor(profile).await {
                Ok(descriptor) => tracing::debug!(
                    profile = %profile,
                    health = ?descriptor.health,
                    "cluster prefetch: descriptor cached"
                ),
                Err(err) => tracing::warn!(
                    profile = %profile,
                    error = %err,
                    "cluster prefetch: the cluster gear does not serve a profile this \
                     process declared, or is not reachable yet; readiness will report it"
                ),
            }
        }
        if expected.is_empty() {
            // One unfiltered call so the accessors are warm even with no markers.
            drop(client.descriptor("").await);
        }
    });
}

/// The wiring error when no source can address cluster.
fn no_address_error() -> ClusterError {
    let [grpc_endpoint, endpoint] = STATIC_ENDPOINT_KEYS;
    ClusterError::InvalidConfig {
        reason: format!(
            "cannot address the cluster gear: no cluster client is registered in this \
             process, no static address is configured, {POD_NAMESPACE_ENV} is unset and \
             no service directory is available. Set `{grpc_endpoint}` (or `{endpoint}`) \
             to the cluster process's gRPC address, for example on a VM or bare-metal \
             host, or set {POD_NAMESPACE_ENV} to use the Kubernetes Service \
             `{CLUSTER_GEAR}.<namespace>.svc.cluster.local:{CLUSTER_GRPC_PORT}`"
        ),
    }
}

/// Registers `client` as the process's remote cluster proxy and schedules
/// descriptor prefetch on it.
fn register_built(hub: &ClientHub, client: RemoteClusterClient) {
    let client: Arc<dyn ClusterClient> = Arc::new(client);
    hub.register_remote_proxy::<dyn ClusterClient>(Arc::clone(&client));
    spawn_descriptor_prefetch(client);
}

/// The wiring closure the framework replays. See the [module docs](self) for
/// the order of sources.
///
/// The signature uses the toolkit's `anyhow::Result` re-export to avoid a
/// direct dependency on `anyhow` for this closure.
// The runtime's platform-plane credential is used by every client this
// function builds. The client attaches `X-ToolKit-Internal-Token` through its
// interceptor when a provider is configured. An existing client keeps its
// credential setup.
fn wire(hub: &ClientHub, input: WireInput) -> toolkit::Result<WireOutcome> {
    // The cluster client is gRPC only: an entry's `transport: grpc` is
    // compiled in, `rest` is a boot error (contract-binding ADR-0004).
    input.report_compiled(&[RemoteTransport::Grpc]);
    // Cluster registers its local client in init; the host wires this
    // registration right after cluster's init when cluster is in the process.
    if hub.try_get_local::<dyn ClusterClient>().is_some() {
        tracing::debug!(
            "cluster wiring: a local cluster client is registered in this process; \
             no channel built"
        );
        return Ok(WireOutcome::Local);
    }

    // A gear's hub view can inherit the process-wide proxy.
    if hub.try_get::<dyn ClusterClient>().is_some() {
        return Ok(WireOutcome::RemoteGrpc {
            service: PROFILE_SERVICE,
        });
    }

    let WireInput {
        resolver, tuning, ..
    } = input;
    let tls = TlsRequirement {
        in_effect: tuning.effective_require_tls(),
        explicit: tuning.require_tls == Some(true),
    };
    let internal_token_provider = tuning.internal_token_provider;
    build_remote(hub, resolver, tls, internal_token_provider.as_ref())
}

/// The registration's `require_tls`, as the two readings the sources use.
#[derive(Clone, Copy)]
struct TlsRequirement {
    /// Set, or the FIPS default. Refuses the static and directory paths.
    in_effect: bool,
    /// Set to `true` in configuration. Also refuses the DNS path.
    explicit: bool,
}

/// The wiring error when `require_tls` refuses a client this function would
/// build.
///
/// The cluster client dials plaintext `http://` only: its channel carries no TLS
/// connector. A generated client refuses a plaintext address under
/// `require_tls`, so this one refuses too rather than ignoring the setting.
fn tls_required_error(source: &str) -> ClusterError {
    ClusterError::InvalidConfig {
        reason: format!(
            "cannot address the cluster gear through {source}: `require_tls` is in effect \
             (`gears.cluster-sdk.clients.consumes.cluster.require_tls`, or the FIPS \
             default for a static or directory address), and the cluster client supports \
             only plaintext `http://` addresses. Set `require_tls: false` where the path \
             to the cluster process is protected by other means (a mesh or a private \
             network)"
        ),
    }
}

/// Steps 3 to 6 of the [module docs](self): builds and registers a remote
/// client from the first address source that applies.
fn build_remote(
    hub: &ClientHub,
    resolver: Arc<dyn EndpointResolver>,
    tls: TlsRequirement,
    internal_token_provider: Option<&InternalTokenProvider>,
) -> toolkit::Result<WireOutcome> {
    if let Some(endpoint) = resolver.static_grpc_endpoint() {
        if tls.in_effect {
            return Err(tls_required_error("the static address").into());
        }
        let client = RemoteClusterClient::connect_lazy(endpoint, internal_token_provider)?;
        tracing::info!(
            endpoint = %endpoint,
            "cluster: registered a remote client (static address from clients.consumes)"
        );
        register_built(hub, client);
        return Ok(WireOutcome::RemoteGrpc {
            service: PROFILE_SERVICE,
        });
    }

    if std::env::var(POD_NAMESPACE_ENV).is_ok_and(|namespace| !namespace.trim().is_empty()) {
        // Unchanged Kubernetes path. A namespace that is not a DNS label is a
        // wiring error from `derive_endpoint`, as before. A blank one reads as
        // unset, as it does there. Only an explicit `require_tls: true` refuses
        // it; the FIPS default does not, so FIPS Kubernetes deployments behind a
        // mesh keep working.
        if tls.explicit {
            return Err(tls_required_error("Kubernetes DNS").into());
        }
        let client = register_remote_client(hub, internal_token_provider)?;
        spawn_descriptor_prefetch(client);
        return Ok(WireOutcome::Remote);
    }

    if hub.try_get::<dyn DirectoryClient>().is_some() {
        if tls.in_effect {
            return Err(tls_required_error("the service directory").into());
        }
        let client =
            RemoteClusterClient::resolving(resolver, PROFILE_SERVICE, internal_token_provider);
        tracing::info!(
            service = PROFILE_SERVICE,
            "cluster: registered a remote client (address resolved through the service \
             directory on each call)"
        );
        register_built(hub, client);
        return Ok(WireOutcome::RemoteGrpc {
            service: PROFILE_SERVICE,
        });
    }

    Err(no_address_error().into())
}

toolkit::inventory::submit! {
    ConsumerRegistration {
        // The SDK owns this registration for every linked consumer. The host
        // reads configuration under this owner even when the gear registry has
        // no matching entry. In that case wiring uses the process-wide hub.
        owner_gear: "cluster-sdk",
        // The host tracks addressing for the provider under its gear name.
        // This SDK registration declares the dependency for readiness.
        dep_gear: CLUSTER_GEAR,
        wire,
    }
}

#[cfg(test)]
#[path = "wiring_tests.rs"]
mod wiring_tests;
