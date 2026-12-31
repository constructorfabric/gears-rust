//! Cluster's hand-written `ConsumerRegistration` — how a deployed consumer finds
//! the cluster gear (DESIGN.md).
//!
//! The SDK submits one inventory registration on behalf of the gears that link
//! it with the `grpc-client` feature. In normal and out-of-process startup, the
//! host wires registrations involving local system gears after system `init`
//! and before system `post_init` and `start`. It wires other consumers after
//! application `init` and before application `post_init` and `start`. Registry
//! clients can wire earlier. Facade resolution uses the client visible to the
//! caller. Only in a process without a host runtime does it invoke DNS
//! registration on an empty hub; inside one, a facade resolved before wiring
//! stays unbound, since only wiring has the process TLS settings.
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
//! # TLS
//!
//! Every address is checked before a channel to it exists (ADR-0013). An
//! `https://` address connects over TLS with the bundle named by
//! `clients.consumes.cluster.tls.bundle`, or else `tls.client.bundle`. Under
//! `tls.between_processes: native` a plaintext address is refused unless it is a
//! loopback IP literal or a UDS (`unix:`), and that exemption holds only
//! while no independent requirement applies: an explicit `require_tls: true`, or
//! an unset one on a FIPS build, refuses every plaintext address, loopback
//! included (ADR-0013 "Exemptions"). In the other modes a plaintext address is
//! refused when `require_tls` is in effect. What differs by source is when the
//! check runs:
//!
//! - step 3: at wiring, so a refused static address fails start-up;
//! - step 4: at wiring too. Kubernetes DNS gives a host and a port but no scheme,
//!   so the wiring chooses it: `https` under `native` or when `require_tls` is in
//!   effect, else `http`. `require_tls` is in effect when it is explicitly `true`,
//!   or when it is unset on a FIPS build in mode `none`. Under `mesh` an unset
//!   value means plaintext to the local proxy. The `https` address uses the same
//!   connector and bundle as a static one, so the server certificate must cover
//!   the Service name `cluster.<namespace>.svc.cluster.local`. The scheme is fixed
//!   when the client is built, and a failed handshake never falls back to `http`;
//! - step 5: for each address the directory returns, when its channel is built. A
//!   refused address fails the RPC with nothing sent.
//!
//! The derived scheme does not relax or replace the checks of the other steps. A
//! static address is checked as configured and never falls through to DNS when it
//! is refused.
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
use toolkit::discovery::{ConsumerRegistration, EndpointResolver, WireOutcome};
use toolkit_contract::runtime::config::InternalTokenProvider;
use toolkit_contract::runtime::tls::ClientTlsContext;
use toolkit_contract::wiring::ClientTuning;

use crate::client::ClusterClient;
use crate::client::remote::{AddressTls, RemoteClusterClient};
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
/// `{scheme}://cluster.{namespace}.svc.cluster.local:{CLUSTER_GRPC_PORT}`, with
/// the namespace from [`POD_NAMESPACE_ENV`]. The scheme follows the policy of a
/// default [`ClientTuning`] with no process TLS settings: `https` when
/// `require_tls` is in effect by default (a FIPS build), else `http`. The
/// wiring derives the same address under its own TLS policy instead (see the
/// [module docs](self)).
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
    derive_endpoint_with_tls(ClientTuning::default().effective_require_tls())
}

/// [`derive_endpoint`] with the scheme chosen by the caller's TLS policy:
/// `https` when `https` is `true`, else `http`.
///
/// # Errors
/// See [`derive_endpoint`].
fn derive_endpoint_with_tls(https: bool) -> Result<String, ClusterError> {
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

    let scheme = if https { "https" } else { "http" };
    Ok(format!(
        "{scheme}://{CLUSTER_GEAR}.{namespace}.svc.cluster.local:{CLUSTER_GRPC_PORT}"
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
/// carries `X-ToolKit-Internal-Token`. `None` attaches nothing. `client_tls`
/// is the process TLS context, forwarded likewise. It also picks the scheme of
/// the derived endpoint by the wiring's rule with `require_tls` unset: `https`
/// under `tls.between_processes: native`, or on a FIPS build in mode `none`,
/// else `http`.
///
/// # Errors
/// [`ClusterError::InvalidConfig`] from [`derive_endpoint`], or when the TLS
/// connector for the derived endpoint cannot be built.
pub fn register_remote_client(
    hub: &ClientHub,
    internal_token_provider: Option<&InternalTokenProvider>,
    client_tls: Option<&ClientTlsContext>,
) -> Result<Arc<dyn ClusterClient>, ClusterError> {
    let https = ClientTuning::default()
        .with_client_tls(client_tls.cloned())
        .effective_require_tls();
    register_dns_client(
        hub,
        internal_token_provider,
        &AddressTls::process_default(client_tls),
        https,
    )
}

/// [`register_remote_client`] with the wiring's own TLS rules. `https` picks
/// the scheme of the derived endpoint, and `tls` checks it like any other
/// address.
fn register_dns_client(
    hub: &ClientHub,
    internal_token_provider: Option<&InternalTokenProvider>,
    tls: &AddressTls,
    https: bool,
) -> Result<Arc<dyn ClusterClient>, ClusterError> {
    if let Some(existing) = hub.try_get::<dyn ClusterClient>() {
        return Ok(existing);
    }
    let endpoint = derive_endpoint_with_tls(https)?;
    // The derived address is a valid URI, and its scheme already satisfies the
    // policy it was chosen by. A failure here means the TLS connector cannot be
    // built from the configured bundle.
    let client =
        RemoteClusterClient::fixed(&endpoint, internal_token_provider, tls).map_err(|err| {
            let [grpc_endpoint, _] = STATIC_ENDPOINT_KEYS;
            ClusterError::InvalidConfig {
                reason: format!(
                    "cannot address the cluster gear through Kubernetes DNS at `{endpoint}`: \
                     {err}. Fix the TLS bundle, or set `{grpc_endpoint}` to address the cluster \
                     process explicitly"
                ),
            }
        })?;
    let client: Arc<dyn ClusterClient> = Arc::new(client);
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
fn wire(
    hub: &ClientHub,
    resolver: Arc<dyn EndpointResolver>,
    tuning: ClientTuning,
) -> toolkit::Result<WireOutcome> {
    // Cluster registers its local client in init before consumer wiring runs.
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

    let tls = WiringTls::new(&tuning)?;
    let internal_token_provider = tuning.internal_token_provider;
    build_remote(hub, resolver, tls, internal_token_provider.as_ref())
}

/// The TLS rules of the addresses this registration may use. See the
/// [module docs](self).
struct WiringTls {
    /// For every address: the static one, the derived one and each address of
    /// the directory.
    address: AddressTls,
    /// Whether the derived DNS address uses `https`: under `native`, or when
    /// `require_tls` is in effect (an explicit `true`, or the FIPS default in
    /// mode `none`).
    derive_https: bool,
}

impl WiringTls {
    /// # Errors
    /// [`ClusterError::InvalidConfig`] when the registration's TLS settings
    /// contradict the process's: an undefined `tls.bundle`, or under `native` a
    /// bundle without `ca` or `require_tls: false`. The start-up check of
    /// `gears.<gear>.clients` covers registered gears, and `cluster-sdk` is not
    /// one, so it is made here.
    fn new(tuning: &ClientTuning) -> Result<Self, ClusterError> {
        let invalid = |reason| ClusterError::InvalidConfig {
            reason: format!("gears.cluster-sdk.clients.consumes.cluster: {reason}"),
        };
        tuning.check_tls().map_err(invalid)?;
        let context = tuning
            .client_tls
            .clone()
            .unwrap_or_default()
            .with_default_bundle(tuning.tls_bundle_name())
            .map_err(invalid)?;
        let effective = tuning.effective_require_tls();
        // `native` has its own rule in the context, with the local exemption.
        let require_tls = effective && !tuning.allows_local_plaintext();
        Ok(Self {
            address: AddressTls::new(Some(&context), require_tls),
            // `native` counts as in effect. The derived host is a DNS name, never
            // local, so the local exemption does not apply to it.
            derive_https: effective,
        })
    }
}

/// A client pinned to the static address `endpoint`, under the TLS rules and
/// with the credential of `tuning`: step 3 of the [module docs](self), for a
/// composition that builds the process's cluster client itself.
///
/// `tuning` is the `gears.cluster-sdk.clients.consumes.cluster` entry with the
/// process's `internal_token_provider` and `client_tls` attached. Of the entry,
/// `tls.bundle` and `require_tls` apply. Building the client performs no I/O.
///
/// # Errors
/// [`ClusterError::InvalidConfig`] when the TLS settings contradict the
/// process's (an undefined bundle, for example), or when `endpoint` is refused
/// by the TLS mode or `require_tls`, or is not a usable URI.
pub fn static_remote_client(
    endpoint: &str,
    tuning: &ClientTuning,
) -> Result<RemoteClusterClient, ClusterError> {
    RemoteClusterClient::fixed(
        endpoint,
        tuning.internal_token_provider.as_ref(),
        &WiringTls::new(tuning)?.address,
    )
}

/// Steps 3 to 6 of the [module docs](self): builds and registers a remote
/// client from the first address source that applies.
fn build_remote(
    hub: &ClientHub,
    resolver: Arc<dyn EndpointResolver>,
    tls: WiringTls,
    internal_token_provider: Option<&InternalTokenProvider>,
) -> toolkit::Result<WireOutcome> {
    if let Some(endpoint) = resolver.static_grpc_endpoint() {
        let client = RemoteClusterClient::fixed(endpoint, internal_token_provider, &tls.address)?;
        tracing::info!(
            endpoint = %toolkit_security::tls::redact_endpoint(endpoint),
            "cluster: registered a remote client (static address from clients.consumes)"
        );
        register_built(hub, client);
        return Ok(WireOutcome::RemoteGrpc {
            service: PROFILE_SERVICE,
        });
    }

    if std::env::var(POD_NAMESPACE_ENV).is_ok_and(|namespace| !namespace.trim().is_empty()) {
        // A namespace that is not a DNS label is a wiring error from
        // `derive_endpoint`. A blank one reads as unset, as it does there.
        let client =
            register_dns_client(hub, internal_token_provider, &tls.address, tls.derive_https)?;
        spawn_descriptor_prefetch(client);
        return Ok(WireOutcome::Remote);
    }

    if hub.try_get::<dyn DirectoryClient>().is_some() {
        let client = RemoteClusterClient::resolving(
            resolver,
            PROFILE_SERVICE,
            internal_token_provider,
            tls.address,
        );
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
