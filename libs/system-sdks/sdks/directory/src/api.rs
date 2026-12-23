//! Directory API - contract for service discovery and instance resolution
//!
//! This gear defines the core traits and types for the directory service API.

use anyhow::Result;
use async_trait::async_trait;
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};
use uuid::Uuid;

use crate::exclusions::{DirectoryExclusionsUnsupported, EndpointExclusions};

/// Represents an endpoint where a service can be reached.
#[derive(Clone, Debug, Default)]
pub struct ServiceEndpoint {
    pub uri: String,
    /// Exclusive monotonic cutoff for routing to this endpoint. Registration
    /// inputs and static endpoints have no Directory cutoff.
    pub route_valid_until: Option<std::time::Instant>,
}

impl PartialEq for ServiceEndpoint {
    fn eq(&self, other: &Self) -> bool {
        self.uri == other.uri
    }
}

impl Eq for ServiceEndpoint {}

impl std::hash::Hash for ServiceEndpoint {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.uri.hash(state);
    }
}

impl ServiceEndpoint {
    pub fn new(uri: impl Into<String>) -> Self {
        Self {
            uri: uri.into(),
            route_valid_until: None,
        }
    }

    /// Set the exclusive deadline after which this route is no longer valid.
    #[must_use]
    pub fn with_route_cutoff(mut self, cutoff: Option<std::time::Instant>) -> Self {
        self.route_valid_until = cutoff;
        self
    }

    #[must_use]
    pub fn http(host: &str, port: u16) -> Self {
        Self::new(format!("http://{host}:{port}"))
    }

    #[must_use]
    pub fn https(host: &str, port: u16) -> Self {
        Self::new(format!("https://{host}:{port}"))
    }

    pub fn uds(path: impl AsRef<std::path::Path>) -> Self {
        Self::new(format!("unix://{}", path.as_ref().display()))
    }
}

/// Label-equality selector over instance labels (k8s `matchLabels` style).
///
/// Matching is equality-AND: an instance matches iff it carries **every**
/// `(key, value)` pair in `match_labels`. An empty selector matches every
/// instance. This is the selector consumed by
/// [`DirectoryClient::resolve_by_labels`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LabelSelector {
    /// Required label equalities; all must match.
    pub match_labels: BTreeMap<String, String>,
}

impl LabelSelector {
    /// An empty selector (matches every instance).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a selector from an existing `matchLabels` map.
    #[must_use]
    pub fn from_match_labels(match_labels: BTreeMap<String, String>) -> Self {
        Self { match_labels }
    }

    /// Add one required label equality, returning `self` for chaining.
    #[must_use]
    pub fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.match_labels.insert(key.into(), value.into());
        self
    }

    /// Whether this selector constrains nothing (matches every instance).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.match_labels.is_empty()
    }

    /// Whether `labels` satisfies every required equality in this selector.
    #[must_use]
    pub fn matches(&self, labels: &BTreeMap<String, String>) -> bool {
        self.match_labels
            .iter()
            .all(|(k, v)| labels.get(k) == Some(v))
    }
}

/// Serving state of a directory instance, projected from the directory's live
/// registration/heartbeat tracking.
///
/// Only [`Ready`](Self::Ready) / [`Healthy`](Self::Healthy) are **serving**;
/// [`Draining`](Self::Draining) is a graceful shutdown (callers should avoid
/// sending new work) and [`Quarantined`](Self::Quarantined) is stale (missed
/// heartbeats). [`Registered`](Self::Registered) is the pre-serving baseline.
/// Exposed on [`ServiceInstanceInfo`] so [`DirectoryClient::resolve_by_labels`]
/// callers can apply their own health policy from a single resolve.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InstanceState {
    /// Registered but not yet serving (no heartbeat / readiness signal).
    #[default]
    Registered,
    /// Dependencies resolved and marked ready.
    Ready,
    /// Serving and heartbeating.
    Healthy,
    /// Missed its heartbeat deadline; not serving, pending eviction.
    Quarantined,
    /// Gracefully shutting down; upstreams should stop routing new work.
    Draining,
    /// State could not be determined.
    Unknown,
}

impl InstanceState {
    /// Whether an instance in this state should receive new traffic
    /// (`Ready` / `Healthy`). All other states are non-serving.
    #[must_use]
    pub fn is_serving(self) -> bool {
        matches!(self, InstanceState::Ready | InstanceState::Healthy)
    }
}

/// What an instance declares about itself in `RegisterInstance` / `Heartbeat`
/// (`cpt-cf-adr-directory-persistence-and-replication`). The directory derives
/// the observable [`InstanceState`] from this
/// plus the instance's lease; this is the only liveness signal an instance
/// writes. Distinct from [`InstanceState`], which is the *observed* projection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReportedState {
    /// Not yet serving (starting up, or failing a readiness check).
    #[default]
    Starting,
    /// Serving and heartbeating.
    Serving,
    /// Gracefully draining; upstreams should stop routing new work.
    Draining,
}

/// Identity of one Directory registration. The caller session identifies
/// create retries. The Directory nonce distinguishes leases even when a
/// backend restart resets the generation counter and a create is replayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegistrationLease {
    pub session_id: Uuid,
    pub generation: u64,
    pub lease_id: Uuid,
}

/// The create attempt is older than its allowed replay window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectoryExpiredRegistrationSession;

impl std::fmt::Display for DirectoryExpiredRegistrationSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("directory: registration session expired")
    }
}

impl std::error::Error for DirectoryExpiredRegistrationSession {}

/// Validate the freshness of a `UUIDv7` session before creating an absent
/// registration. The returned deadline bounds how long the session receipt
/// must be retained. Active registrations and their retries use the stored
/// lease instead of checking the age of their session.
///
/// # Errors
/// Returns an error when the UUID is invalid, expired or too far in the future.
pub fn registration_session_expires_at(session_id: Uuid, now: SystemTime) -> Result<SystemTime> {
    let invalid = || DirectoryInvalidArgument::new("invalid registration session");
    if session_id.get_version_num() != 7 {
        return Err(invalid().into());
    }
    let timestamp = session_id.get_timestamp().ok_or_else(invalid)?;
    let (seconds, nanos) = timestamp.to_unix();
    let created = SystemTime::UNIX_EPOCH + Duration::new(seconds, nanos);
    let expired = created + Duration::from_secs(3_600);
    let skew = Duration::from_secs(5);
    if created > now + skew {
        return Err(invalid().into());
    }
    if now >= expired {
        return Err(DirectoryExpiredRegistrationSession.into());
    }
    Ok(expired + skew)
}

/// Acknowledgement returned by a successful registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegisterAck {
    pub lease: RegistrationLease,
    /// Lease TTL the directory granted, if it returned one. A new worker
    /// heartbeats every `lease_ttl / 3`; `None` means the directory returned no
    /// TTL and the worker falls back to its configured heartbeat interval.
    pub lease_ttl: Option<std::time::Duration>,
}

/// Information about a service instance
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ServiceInstanceInfo {
    /// Gear name this instance belongs to
    pub gear: String,
    /// Unique instance identifier
    pub instance_id: String,
    /// Primary endpoint for the instance
    pub endpoint: Option<ServiceEndpoint>,
    /// Optional version string
    pub version: Option<String>,
    /// REST endpoint (HTTP base URL) for this instance, or `None` if the gear
    /// exposes no REST API. This is the address the edge reverse-proxy actually
    /// dials for REST routing.
    pub rest_endpoint: Option<ServiceEndpoint>,
    /// Stable content token for the published `OpenAPI` spec, if any.
    ///
    /// Enumeration is deliberately spec-free: only this hash rides along, never
    /// the full document (the edge fetches it from the instance's
    /// `/.well-known/openapi.json` and verifies it against this hash). The hash
    /// lets a consumer detect a spec change without inlining N copies of the
    /// document.
    pub openapi_spec_hash: Option<String>,
    /// Published gRPC services as `(service name, endpoint)` pairs.
    ///
    /// Kept as an ordered list rather than a map so it round-trips a repeated
    /// proto field without reordering; service names are unique per instance.
    /// Returned by `list_instances`, `resolve_by_labels` and
    /// `resolve_instances` on every transport. Empty when the directory that
    /// answered predates per-service endpoints. Treat a missing service as
    /// unavailable: [`endpoint`](Self::endpoint) can belong to another service
    /// or to REST.
    pub grpc_services: Vec<(String, ServiceEndpoint)>,
    /// Stable addressing labels published by this instance (k8s `matchLabels`
    /// style). Used by [`DirectoryClient::resolve_by_labels`] to select shards
    /// or peers within a directory name.
    pub labels: BTreeMap<String, String>,
    /// Live serving state, so a `resolve_by_labels` caller can apply its own
    /// health policy without a second call. Defaults to
    /// [`InstanceState::Registered`].
    pub state: InstanceState,
}

impl ServiceInstanceInfo {
    /// Start a projection for `gear` / `instance_id` with no primary endpoint
    /// and no optional metadata. Chain the `with_*` builders to populate it.
    /// `#[non_exhaustive]` means callers must use this builder rather than a
    /// struct literal, so future fields stay additive.
    #[must_use]
    pub fn new(gear: impl Into<String>, instance_id: impl Into<String>) -> Self {
        Self {
            gear: gear.into(),
            instance_id: instance_id.into(),
            ..Self::default()
        }
    }

    /// Set the primary endpoint (`None` for an instance with no primary
    /// endpoint).
    #[must_use]
    pub fn with_endpoint(mut self, endpoint: Option<ServiceEndpoint>) -> Self {
        self.endpoint = endpoint;
        self
    }

    /// Set the optional version string.
    #[must_use]
    pub fn with_version(mut self, version: Option<String>) -> Self {
        self.version = version;
        self
    }

    /// Set the optional REST endpoint.
    #[must_use]
    pub fn with_rest_endpoint(mut self, rest_endpoint: Option<ServiceEndpoint>) -> Self {
        self.rest_endpoint = rest_endpoint;
        self
    }

    /// Set the optional `OpenAPI` spec content token.
    #[must_use]
    pub fn with_openapi_spec_hash(mut self, openapi_spec_hash: Option<String>) -> Self {
        self.openapi_spec_hash = openapi_spec_hash;
        self
    }

    /// Set the published gRPC services.
    #[must_use]
    pub fn with_grpc_services(mut self, grpc_services: Vec<(String, ServiceEndpoint)>) -> Self {
        self.grpc_services = grpc_services;
        self
    }

    /// Set the stable addressing labels.
    #[must_use]
    pub fn with_labels(mut self, labels: BTreeMap<String, String>) -> Self {
        self.labels = labels;
        self
    }

    /// Set the live serving state.
    #[must_use]
    pub fn with_state(mut self, state: InstanceState) -> Self {
        self.state = state;
        self
    }

    /// Drop the stable addressing labels, returning `self`.
    ///
    /// The shared transform every [`DirectoryClient::list_all_instances`]
    /// implementation applies so the cross-gear snapshot omits labels
    /// identically across transports — see that method's doc for why.
    #[must_use]
    pub fn without_labels(mut self) -> Self {
        self.labels.clear();
        self
    }
}

/// Information for registering a new gear instance
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RegisterInstanceInfo {
    /// Client-generated identity for a create attempt. Retain it when retrying
    /// after a lost response. Use a fresh ID after a confirmed lease expiry.
    pub session_id: Uuid,
    /// Proof of ownership for an update. A retried create leaves this unset.
    pub lease: Option<RegistrationLease>,
    /// Gear name
    pub gear: String,
    /// Unique instance identifier
    pub instance_id: String,
    /// Published gRPC services as `(service name, endpoint)` pairs (service
    /// names are unique per instance; ordered to mirror the proto repeated
    /// field rather than reordered into a map).
    pub grpc_services: Vec<(String, ServiceEndpoint)>,
    /// Optional version string
    pub version: Option<String>,
    /// Optional REST endpoint (HTTP base URL) exposed by the gear.
    pub rest_endpoint: Option<ServiceEndpoint>,
    /// Lowercase-hex SHA-256 of the `OpenAPI` document the instance serves, or
    /// `None` if the gear publishes no document. This is what the directory
    /// stores and returns in [`ServiceInstanceInfo::openapi_spec_hash`]; the
    /// edge fetches the document from the instance and verifies it against the
    /// hash.
    pub openapi_spec_hash: Option<String>,
    /// Stable addressing labels for this instance (k8s `matchLabels` style).
    pub labels: BTreeMap<String, String>,
    /// State the registrant declares about itself, or `None` when
    /// unspecified. On a new record `None` means [`ReportedState::Starting`];
    /// on a re-registration `None` leaves the stored state unchanged.
    pub reported_state: Option<ReportedState>,
}

impl RegisterInstanceInfo {
    /// Start a registration for `gear` / `instance_id` with no endpoints,
    /// version, spec, or labels. Chain the `with_*` builders to populate it.
    #[must_use]
    pub fn new(gear: impl Into<String>, instance_id: impl Into<String>) -> Self {
        Self {
            session_id: Uuid::now_v7(),
            gear: gear.into(),
            instance_id: instance_id.into(),
            ..Self::default()
        }
    }

    /// Update the registration identified by this lease.
    #[must_use]
    pub fn with_lease(mut self, lease: RegistrationLease) -> Self {
        self.session_id = lease.session_id;
        self.lease = Some(lease);
        self
    }

    /// Set the published gRPC services.
    #[must_use]
    pub fn with_grpc_services(mut self, grpc_services: Vec<(String, ServiceEndpoint)>) -> Self {
        self.grpc_services = grpc_services;
        self
    }

    /// Set the version string.
    #[must_use]
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }

    /// Set the REST endpoint (HTTP base URL).
    #[must_use]
    pub fn with_rest_endpoint(mut self, rest_endpoint: ServiceEndpoint) -> Self {
        self.rest_endpoint = Some(rest_endpoint);
        self
    }

    /// Set the lowercase-hex SHA-256 of the published `OpenAPI` document.
    #[must_use]
    pub fn with_openapi_spec_hash(mut self, openapi_spec_hash: impl Into<String>) -> Self {
        self.openapi_spec_hash = Some(openapi_spec_hash.into());
        self
    }

    /// Set the stable addressing labels.
    ///
    /// Re-registration replaces the directory entry, but an **empty** label
    /// set is treated as "preserve the stored labels", not "clear them" (see
    /// `GearManager::with_metadata_of`, which treats an absent REST endpoint,
    /// `OpenAPI` spec or gRPC service set the same way): the periodic self-heal
    /// and REST augmentation re-register without labels and must not erase a
    /// shard's identity. A non-empty set replaces the stored one. Clearing labels
    /// outright is therefore intentionally not expressible — an instance's
    /// labels are its static shard/peer identity for its lifetime; changing
    /// them means restarting with new configuration.
    #[must_use]
    pub fn with_labels(mut self, labels: BTreeMap<String, String>) -> Self {
        self.labels = labels;
        self
    }

    /// Set the state the registrant declares about itself.
    #[must_use]
    pub fn with_reported_state(mut self, reported: ReportedState) -> Self {
        self.reported_state = Some(reported);
        self
    }
}

/// A resolved gRPC service and the endpoint it is reachable at.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GrpcServiceInfo {
    /// Fully-qualified gRPC service name (e.g. `payment.v1.PaymentApi`).
    pub service_name: String,
    /// Endpoint the service is reachable at.
    pub endpoint: ServiceEndpoint,
}

impl GrpcServiceInfo {
    pub fn new(service_name: impl Into<String>, endpoint: ServiceEndpoint) -> Self {
        Self {
            service_name: service_name.into(),
            endpoint,
        }
    }
}

/// Sentinel error wrapped via `anyhow::Error` to signal "the requested gear or
/// service is not registered (or has no live instance)" through the
/// [`DirectoryClient`] trait. Consumers downcast to this type to distinguish a
/// not-ready provider (eventual readiness) from a directory-backend failure —
/// see `toolkit::discovery::DirectoryEndpointResolver`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryNotFound {
    /// What was being looked up — e.g. `"gear foo"` or `"service foo.Bar"`.
    pub resource: String,
}

impl DirectoryNotFound {
    pub fn new(resource: impl Into<String>) -> Self {
        Self {
            resource: resource.into(),
        }
    }
}

impl std::fmt::Display for DirectoryNotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "directory: not found: {}", self.resource)
    }
}

impl std::error::Error for DirectoryNotFound {}

/// Sentinel error wrapped via `anyhow::Error` to signal "client-supplied
/// argument is malformed" (e.g. invalid UUID) through the [`DirectoryClient`]
/// trait. Allows the gRPC server boundary to return `Status::invalid_argument`
/// instead of mislabeling a client bug as an internal failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryInvalidArgument {
    /// Human-readable description of what was invalid.
    pub message: String,
}

impl DirectoryInvalidArgument {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for DirectoryInvalidArgument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "directory: invalid argument: {}", self.message)
    }
}

impl std::error::Error for DirectoryInvalidArgument {}

/// Sentinel error (wrapped via `anyhow::Error`) signalling a **permanent**
/// authorization refusal: retrying the identical request can never turn a "no"
/// into a "yes". Carries the gRPC `PermissionDenied` code across the
/// [`DirectoryClient`] boundary (otherwise lost when a `tonic::Status` is
/// stringified) so the presence loop stops retrying and logs loudly instead of
/// spinning at `warn!`. Reached when the peer is not authorized for the gear, its
/// namespace / trust domain is not allowlisted, the gear is not a configured
/// publisher of a scoped contract or service, or a service name is *pinned* to
/// another gear (a non-recoverable [`DirectoryServiceNameConflict`]; a recoverable
/// one is `FailedPrecondition`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryPermissionDenied {
    /// Human-readable description of why the call was refused.
    pub message: String,
}

impl DirectoryPermissionDenied {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for DirectoryPermissionDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "directory: permission denied: {}", self.message)
    }
}

impl std::error::Error for DirectoryPermissionDenied {}

/// A different registration owns the requested instance. A caller must
/// stop mutating the instance rather than retry with a fresh session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectoryLeaseConflict;

impl std::fmt::Display for DirectoryLeaseConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("directory: registration lease conflict")
    }
}

impl std::error::Error for DirectoryLeaseConflict {}

/// Sentinel error signalling "a gRPC service name in this registration is already
/// owned by a *different* gear" (single-gear ownership is enforced atomically in
/// `GearManager::register_instance`). The gRPC boundary logs the conflicting
/// `service_name` / `owner` server-side and returns a static-message status whose
/// code depends on [`recoverable`](Self::recoverable):
///
/// - `recoverable` → `Status::failed_precondition`: another gear merely
///   *currently advertises* the name; it clears when that gear deregisters, so
///   the registrant retries.
/// - not `recoverable` → `Status::permission_denied`: the name is pinned to
///   another gear by the ownership map; retrying can never reassign it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryServiceNameConflict {
    /// The gRPC service name that is already owned.
    pub service_name: String,
    /// The gear that currently owns `service_name`.
    pub owner: String,
    /// Whether waiting could clear the conflict (see the type docs). `true` for
    /// a current-advertiser conflict, `false` for a pinned-ownership conflict.
    pub recoverable: bool,
}

impl std::fmt::Display for DirectoryServiceNameConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "directory: gRPC service name '{}' already owned by gear '{}'",
            self.service_name, self.owner
        )
    }
}

impl std::error::Error for DirectoryServiceNameConflict {}

/// Sentinel error: the gRPC service is shared by several gears, one per scope,
/// so its name alone does not identify a provider. Resolve it by contract and
/// scope through [`DirectoryClient::resolve_instances`] instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryScopeRequired {
    /// The scoped gRPC service name.
    pub service_name: String,
}

impl DirectoryScopeRequired {
    pub fn new(service_name: impl Into<String>) -> Self {
        Self {
            service_name: service_name.into(),
        }
    }
}

impl std::fmt::Display for DirectoryScopeRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "directory: gRPC service '{}' is scoped and cannot be resolved by name alone",
            self.service_name
        )
    }
}

impl std::error::Error for DirectoryScopeRequired {}

/// Sentinel error: the directory that answered, or this client, does not
/// support the operation. Never retry it as a wider or unqualified lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectoryUnsupported {
    /// The unsupported operation.
    pub operation: &'static str,
}

impl DirectoryUnsupported {
    #[must_use]
    pub fn new(operation: &'static str) -> Self {
        Self { operation }
    }
}

impl std::fmt::Display for DirectoryUnsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "directory: {} is not supported", self.operation)
    }
}

impl std::error::Error for DirectoryUnsupported {}

/// Sentinel error: the directory cannot answer the lookup at the moment, for
/// example because it cannot trust the clock its leases depend on. It says
/// nothing about whether a provider exists, so it is never a
/// [`DirectoryNotFound`]. A later lookup can succeed, but the condition can
/// also last until an operator restores the directory.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DirectoryUnavailable {
    /// Human-readable description of why the lookup has no answer.
    pub message: String,
}

impl DirectoryUnavailable {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for DirectoryUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "directory: unavailable: {}", self.message)
    }
}

impl std::error::Error for DirectoryUnavailable {}

/// Directory API trait for service discovery and instance management
///
/// This trait defines the contract for interacting with the gear directory.
/// It can be implemented by:
/// - A local implementation that delegates to `GearManager`
/// - A gRPC client for out-of-process gears
#[async_trait]
pub trait DirectoryClient: Send + Sync {
    /// Resolve a gRPC service by its logical name to an endpoint.
    ///
    /// Fails with [`DirectoryScopeRequired`] for a service the directory is
    /// configured to share between gears: any of them could be returned.
    async fn resolve_grpc_service(&self, service_name: &str) -> Result<ServiceEndpoint>;

    /// Resolve a REST endpoint (HTTP base URL) for a gear by its name.
    ///
    /// Returns the base URL (e.g. `http://billing:8080`) that callers use to
    /// make REST requests to the resolved gear.
    async fn resolve_rest_service(&self, gear_name: &str) -> Result<ServiceEndpoint>;

    /// Resolve a gRPC service to a serving endpoint at an address that is not
    /// in `excluded`.
    ///
    /// `Ok` means the exclusions were applied: the endpoint belongs to a
    /// [serving](InstanceState::is_serving) instance and is not at an excluded
    /// address. Unlike [`resolve_grpc_service`](Self::resolve_grpc_service),
    /// this never falls back to a non-serving instance. The lookup changes
    /// neither the registry nor the rotation of ordinary lookups.
    ///
    /// # Errors
    /// - [`DirectoryNotFound`] when there is no serving alternative.
    /// - [`DirectoryUnavailable`] when the directory is unreachable or could
    ///   not evaluate the lookup. An alternative may exist.
    /// - [`DirectoryScopeRequired`] for a service shared between gears, as in
    ///   [`resolve_grpc_service`](Self::resolve_grpc_service).
    /// - [`DirectoryExclusionsUnsupported`] when the implementation or the
    ///   remote server does not acknowledge exclusions. The default body
    ///   returns it, so an implementation without support fails closed.
    async fn resolve_grpc_service_excluding(
        &self,
        _service_name: &str,
        _excluded: &EndpointExclusions,
    ) -> Result<ServiceEndpoint> {
        Err(DirectoryExclusionsUnsupported.into())
    }

    /// Resolve a gear's REST endpoint to a serving endpoint at an address that
    /// is not in `excluded`.
    ///
    /// Gives the same guarantees and errors as
    /// [`resolve_grpc_service_excluding`](Self::resolve_grpc_service_excluding).
    async fn resolve_rest_service_excluding(
        &self,
        _gear_name: &str,
        _excluded: &EndpointExclusions,
    ) -> Result<ServiceEndpoint> {
        Err(DirectoryExclusionsUnsupported.into())
    }

    /// List all service instances for a given gear.
    ///
    /// Entries are **spec-free**: only the `openapi_spec_hash` is carried, never
    /// the full `OpenAPI` document, so a multi-instance response stays
    /// bounded regardless of spec size. Consumers fetch the document directly
    /// from the instance's `/.well-known/openapi.json` and verify it against the
    /// hash; the hash lets a consumer detect a spec change without inlining N
    /// copies of the document.
    ///
    /// An endpoint-less instance is still returned (`endpoint`/`rest_endpoint` =
    /// `None`, never an empty-URI sentinel): *no-endpoint, not an error*. Only
    /// [`list_all_instances`](Self::list_all_instances), which needs a dialable
    /// URI, drops such entries.
    async fn list_instances(&self, gear: &str) -> Result<Vec<ServiceInstanceInfo>>;

    /// Resolve instances of `gear` whose labels satisfy `selector`.
    ///
    /// Matching is equality-AND (k8s `matchLabels`): an instance matches iff
    /// it carries **every** `(key, value)` pair in the selector; an empty
    /// selector matches every instance of the name.
    ///
    /// The returned set is **not** health-filtered — matched instances are
    /// returned regardless of readiness/heartbeat state, each carrying its
    /// `instance_id`, `labels`, endpoints, and live
    /// [`state`](ServiceInstanceInfo::state). Applying liveness policy (e.g.
    /// keeping only [`InstanceState::is_serving`]) is the caller's
    /// responsibility.
    ///
    /// Nor is it **endpoint-filtered**: a matched instance that advertises no
    /// endpoint yet is still returned (`endpoint`/`rest_endpoint` = `None`) —
    /// *no-endpoint, not an error* — so the caller can fall back rather than
    /// have the match silently hidden.
    ///
    /// Returned entries are **spec-free** on every implementation — the full
    /// `OpenAPI` document is omitted (only its hash is carried), so the
    /// polled resolve payload stays bounded; the caller fetches documents from
    /// the instance's `/.well-known/openapi.json`. This holds regardless of
    /// whether the selector is empty. The default body enumerates via
    /// [`list_instances`](Self::list_instances) and filters in-process;
    /// transport-backed clients (e.g. the gRPC client) override it to push the
    /// selector server-side.
    ///
    /// Label-based selection is effectively **out-of-process only**. Labels are
    /// published from the `OoP` serve path's configuration (`oop_http.labels`);
    /// the in-process registration path (grpc-hub start phase /
    /// `run_directory_register_phase`) has no label source, so an in-process
    /// gear carries no labels and a non-empty selector never matches it. This
    /// matches the deployment model: shards/peers are distinct instances
    /// (separate pods/processes), which is inherently the `OoP` topology.
    async fn resolve_by_labels(
        &self,
        gear: &str,
        selector: &LabelSelector,
    ) -> Result<Vec<ServiceInstanceInfo>> {
        // cancel-safe: the single await precedes any mutation; cancelling here
        // just drops the in-flight list and leaves no partial state.
        let instances = self.list_instances(gear).await?;
        // Entries are spec-free by construction — `ServiceInstanceInfo` carries
        // only the `openapi_spec_hash`, never the full OpenAPI document.
        Ok(instances
            .into_iter()
            .filter(|i| selector.matches(&i.labels))
            .collect())
    }

    /// Resolve instances across **every** gear whose labels satisfy
    /// `selector`, in one directory request.
    ///
    /// Use this when the publishing gear is unknown. The selector must not be
    /// empty. Matching, health and endpoint rules are those of
    /// [`resolve_by_labels`](Self::resolve_by_labels): every exact match is
    /// returned with its live state, per-service gRPC endpoints and route
    /// cutoff, whether or not it is serving.
    ///
    /// Labels are published by the instance and grant no authority. The
    /// directory verifies only the scoped-contract claim
    /// ([`SCOPED_CONTRACT_LABEL`](crate::SCOPED_CONTRACT_LABEL) with
    /// [`SCOPED_SCOPE_LABEL`](crate::SCOPED_SCOPE_LABEL)) against its
    /// configured publishers. To pick the one serving target of a scoped
    /// contract, use [`ScopedContract::resolve`](crate::ScopedContract::resolve).
    ///
    /// # Errors
    /// - [`DirectoryInvalidArgument`] for an empty or malformed selector.
    /// - [`DirectoryUnavailable`] when the directory cannot answer now. An
    ///   empty list always means that no instance matches.
    /// - [`DirectoryUnsupported`] when the directory lacks this lookup. The
    ///   default body returns it because the other lookups cannot express this
    ///   query: the cross-gear snapshot carries no labels.
    async fn resolve_instances(
        &self,
        selector: &LabelSelector,
    ) -> Result<Vec<ServiceInstanceInfo>> {
        crate::scoped::validate_cross_gear_selector(selector)?;
        Err(DirectoryUnsupported::new("cross-gear instance lookup").into())
    }

    /// List every service instance across all registered gears.
    ///
    /// Used by the edge gateway to discover which gears (and their REST
    /// endpoints) to reverse-proxy. This is a lightweight discovery snapshot.
    /// Like every enumeration path, it is **spec-free**: entries carry only the
    /// `openapi_spec_hash`, never the full `OpenAPI` document. The edge fetches
    /// a gear's document from the instance's `/.well-known/openapi.json` when it
    /// sees a hash it has not cached, and verifies it against the hash.
    ///
    /// The returned instances also do **not** carry `labels`: every
    /// implementation applies [`ServiceInstanceInfo::without_labels`] so the
    /// snapshot omits them identically regardless of transport. Labels drive
    /// the targeted [`resolve_by_labels`](Self::resolve_by_labels) path, not
    /// this snapshot.
    async fn list_all_instances(&self) -> Result<Vec<ServiceInstanceInfo>>;

    /// Create a registration, retry a create with the same session, or
    /// update an existing registration using its lease.
    async fn register_with_lease(&self, info: RegisterInstanceInfo) -> Result<RegisterAck>;

    /// Register and discard the lease, for callers that never renew or remove
    /// the record. Long-lived registrars keep the acknowledgment.
    async fn register_instance(&self, info: RegisterInstanceInfo) -> Result<()> {
        self.register_with_lease(info).await.map(|_| ())
    }

    /// Deregister the exact registration identified by the lease.
    async fn deregister_instance(
        &self,
        gear: &str,
        instance_id: &str,
        lease: RegistrationLease,
    ) -> Result<()>;

    /// Renew the registration and optionally update its reported state.
    /// `None` reports `Serving`. Use `Draining` for graceful shutdown.
    async fn heartbeat(
        &self,
        gear: &str,
        instance_id: &str,
        lease: RegistrationLease,
        reported: Option<ReportedState>,
    ) -> Result<()>;
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn test_service_endpoint_creation() {
        let http_ep = ServiceEndpoint::http("localhost", 8080);
        assert_eq!(http_ep.uri, concat!("http", "://localhost:8080"));

        let https_endpoint = ServiceEndpoint::https("localhost", 8443);
        assert_eq!(https_endpoint.uri, "https://localhost:8443");

        let uds_ep = ServiceEndpoint::uds("/tmp/socket.sock");
        assert!(uds_ep.uri.starts_with("unix://"));
        assert!(uds_ep.uri.contains("socket.sock"));

        let custom_ep = ServiceEndpoint::new(concat!("http", "://example.com"));
        assert_eq!(custom_ep.uri, concat!("http", "://example.com"));
    }

    #[test]
    fn test_register_instance_info() {
        let info = RegisterInstanceInfo::new("test_gear", "instance1")
            .with_grpc_services(vec![(
                "test.Service".to_owned(),
                ServiceEndpoint::http("127.0.0.1", 8001),
            )])
            .with_version("1.0.0");

        assert_eq!(info.gear, "test_gear");
        assert_eq!(info.instance_id, "instance1");
        assert_eq!(info.grpc_services.len(), 1);
        assert!(info.rest_endpoint.is_none());
        assert!(info.openapi_spec_hash.is_none());
        assert!(info.labels.is_empty());
    }

    #[test]
    fn test_register_instance_info_with_rest() {
        let info = RegisterInstanceInfo {
            session_id: Uuid::now_v7(),
            lease: None,
            gear: "billing".to_owned(),
            instance_id: "instance1".to_owned(),
            grpc_services: vec![],
            version: Some("2.0.0".to_owned()),
            labels: BTreeMap::new(),
            rest_endpoint: Some(ServiceEndpoint::http("billing", 8080)),
            openapi_spec_hash: Some("a".repeat(64)),
            reported_state: None,
        };

        assert_eq!(info.gear, "billing");
        assert_eq!(
            info.rest_endpoint.as_ref().unwrap().uri,
            concat!("http", "://billing:8080")
        );
        assert!(info.openapi_spec_hash.is_some());
    }

    fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn label_selector_equality_and_matches() {
        let selector = LabelSelector::new()
            .with("shard", "7")
            .with("role", "ingest");

        // Superset of the required labels matches.
        assert!(selector.matches(&labels(&[
            ("shard", "7"),
            ("role", "ingest"),
            ("extra", "x"),
        ])));
        // Missing one required key fails.
        assert!(!selector.matches(&labels(&[("shard", "7")])));
        // Wrong value on a required key fails.
        assert!(!selector.matches(&labels(&[("shard", "8"), ("role", "ingest")])));
    }

    #[test]
    fn empty_label_selector_matches_everything() {
        let selector = LabelSelector::new();
        assert!(selector.is_empty());
        assert!(selector.matches(&BTreeMap::new()));
        assert!(selector.matches(&labels(&[("shard", "7")])));
    }

    struct StaticDirectory {
        instances: Vec<ServiceInstanceInfo>,
    }

    #[async_trait]
    impl DirectoryClient for StaticDirectory {
        async fn resolve_grpc_service(&self, service_name: &str) -> Result<ServiceEndpoint> {
            Err(DirectoryNotFound::new(format!("service {service_name}")).into())
        }
        async fn resolve_rest_service(&self, gear_name: &str) -> Result<ServiceEndpoint> {
            Err(DirectoryNotFound::new(format!("gear {gear_name}")).into())
        }
        async fn list_instances(&self, gear: &str) -> Result<Vec<ServiceInstanceInfo>> {
            Ok(self
                .instances
                .iter()
                .filter(|i| i.gear == gear)
                .cloned()
                .collect())
        }
        async fn list_all_instances(&self) -> Result<Vec<ServiceInstanceInfo>> {
            Ok(self.instances.clone())
        }
        async fn register_with_lease(
            &self,
            info: RegisterInstanceInfo,
        ) -> Result<super::RegisterAck> {
            let session_id = info.session_id;
            Ok(super::RegisterAck {
                lease: super::RegistrationLease {
                    session_id,
                    generation: 1,
                    lease_id: session_id,
                },
                lease_ttl: None,
            })
        }
        async fn deregister_instance(
            &self,
            _gear: &str,
            _instance_id: &str,
            _lease: super::RegistrationLease,
        ) -> Result<()> {
            Ok(())
        }
        async fn heartbeat(
            &self,
            _gear: &str,
            _instance_id: &str,
            _lease: super::RegistrationLease,
            _reported: Option<super::ReportedState>,
        ) -> Result<()> {
            Ok(())
        }
    }

    fn instance(id: &str, labels_pairs: &[(&str, &str)]) -> ServiceInstanceInfo {
        ServiceInstanceInfo {
            gear: "worker".to_owned(),
            instance_id: id.to_owned(),
            labels: labels(labels_pairs),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn filtered_lookups_are_unsupported_by_default() {
        let dir = StaticDirectory { instances: vec![] };
        let excluded = EndpointExclusions::new(["http://failed:8080"]).unwrap();
        for result in [
            dir.resolve_grpc_service_excluding("worker.Svc", &excluded)
                .await,
            dir.resolve_rest_service_excluding("worker", &excluded)
                .await,
        ] {
            assert!(result.unwrap_err().is::<DirectoryExclusionsUnsupported>());
        }
    }

    #[tokio::test]
    async fn resolve_by_labels_default_filters_by_equality_and() {
        let dir = StaticDirectory {
            instances: vec![
                instance("a", &[("shard", "7")]),
                instance("b", &[("shard", "8")]),
                instance("c", &[("shard", "7"), ("role", "ingest")]),
            ],
        };

        let selector = LabelSelector::new().with("shard", "7");
        let mut matched = dir
            .resolve_by_labels("worker", &selector)
            .await
            .unwrap()
            .into_iter()
            .map(|i| i.instance_id)
            .collect::<Vec<_>>();
        matched.sort();
        assert_eq!(matched, vec!["a".to_owned(), "c".to_owned()]);

        // An empty selector returns every instance of the name.
        let all = dir
            .resolve_by_labels("worker", &LabelSelector::new())
            .await
            .unwrap();
        assert_eq!(all.len(), 3);
    }

    #[tokio::test]
    async fn cross_gear_lookup_fails_closed_without_an_implementation() {
        let dir = StaticDirectory {
            instances: vec![instance("a", &[("shard", "7")])],
        };
        let unsupported = dir
            .resolve_instances(&LabelSelector::new().with("shard", "7"))
            .await
            .unwrap_err();
        assert!(unsupported.is::<DirectoryUnsupported>());
        let empty = dir
            .resolve_instances(&LabelSelector::new())
            .await
            .unwrap_err();
        assert!(empty.is::<DirectoryInvalidArgument>());
    }
}
