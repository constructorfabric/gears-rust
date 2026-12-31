//! gRPC client implementation of Directory API
//!
//! This client allows remote gears to discover and resolve services via gRPC.

use anyhow::Result;
use async_trait::async_trait;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;

use std::time::{Duration, Instant};

use crate::api::{
    DirectoryClient, DirectoryInvalidArgument, DirectoryLeaseConflict, DirectoryNotFound,
    DirectoryPermissionDenied, DirectoryScopeRequired, DirectoryUnavailable, DirectoryUnsupported,
    InstanceState, LabelSelector, RegisterAck, RegisterInstanceInfo, RegistrationLease,
    ReportedState, ServiceEndpoint, ServiceInstanceInfo,
};
use crate::exclusions::{DirectoryExclusionsUnsupported, EndpointExclusions};
use crate::scoped::validate_cross_gear_selector;
use crate::{ProtoInstanceState, ProtoRegistrationLease, ProtoReportedState};
use std::collections::BTreeMap;
use toolkit_transport_grpc::InternalAuthInterceptor;
use toolkit_transport_grpc::client::{GrpcClientConfig, connect_lazy, connect_with_retry};

use crate::{
    DeregisterInstanceRequest, DirectoryServiceClient, GrpcServiceEndpoint, HeartbeatRequest,
    InstanceInfo, ListAllInstancesRequest, ListInstancesRequest, RegisterInstanceRequest,
    ResolveGrpcServiceRequest, ResolveRestServiceRequest,
};

fn lease_to_proto(lease: RegistrationLease) -> ProtoRegistrationLease {
    ProtoRegistrationLease {
        session_id: lease.session_id.to_string(),
        generation: lease.generation,
        lease_id: lease.lease_id.to_string(),
    }
}

/// Map a domain [`ReportedState`] onto the proto discriminant for the wire.
fn reported_to_proto(reported: ReportedState) -> i32 {
    match reported {
        ReportedState::Starting => ProtoReportedState::Starting as i32,
        ReportedState::Serving => ProtoReportedState::Serving as i32,
        ReportedState::Draining => ProtoReportedState::Draining as i32,
    }
}

/// The directory channel wrapped with the platform-plane
/// [`InternalAuthInterceptor`], which attaches the gear's internal token
/// (`x-toolkit-internal-token`) to every outbound system call. A
/// [`disabled`](InternalAuthInterceptor::disabled) interceptor attaches
/// nothing (Profile 1 / no platform-plane credential).
type AuthedChannel = InterceptedService<Channel, InternalAuthInterceptor>;

/// Map a lookup RPC's `tonic::Status` onto the directory's typed sentinels.
///
/// The status code is the only thing distinguishing "this name is not
/// registered" from "the directory is unreachable", and stringifying the status
/// throws it away. Callers downcast the result: `DirectoryEndpointResolver`
/// turns `DirectoryNotFound` into `Ok(None)` (a provider that has not come up
/// yet — routine during startup) and anything else into a real error.
/// `Unavailable` covers both an unreachable directory and one that cannot
/// answer at the moment.
fn lookup_error(resource: &str, status: &tonic::Status) -> anyhow::Error {
    match status.code() {
        tonic::Code::NotFound => DirectoryNotFound::new(resource.to_owned()).into(),
        tonic::Code::InvalidArgument => {
            DirectoryInvalidArgument::new(status.message().to_owned()).into()
        }
        tonic::Code::Unavailable => {
            DirectoryUnavailable::new(format!("lookup for {resource}: {}", status.message())).into()
        }
        code => anyhow::anyhow!(
            "directory lookup for {resource} failed: gRPC {code:?}: {}",
            status.message()
        ),
    }
}

/// Rebuild [`DirectoryScopeRequired`] from an ordinary or filtered gRPC service
/// lookup. The directory answers only a scoped service with this code.
fn scope_required(service_name: &str, status: &tonic::Status) -> Option<anyhow::Error> {
    (status.code() == tonic::Code::FailedPrecondition)
        .then(|| DirectoryScopeRequired::new(service_name).into())
}

/// Map a filtered lookup's `tonic::Status`. A server whose Directory cannot
/// apply exclusions answers `Unimplemented`, and its message is kept as context.
/// Other codes keep their ordinary lookup meaning.
fn filtered_lookup_error(resource: &str, status: &tonic::Status) -> anyhow::Error {
    if status.code() == tonic::Code::Unimplemented {
        return anyhow::Error::new(DirectoryExclusionsUnsupported).context(format!(
            "directory cannot apply exclusions to the lookup for {resource}: {}",
            status.message()
        ));
    }
    lookup_error(resource, status)
}

/// Accept a filtered response only if the server acknowledged the exclusions
/// and the endpoint honors them. A server that predates exclusions ignores the
/// request field and returns an ordinary, unacknowledged endpoint.
fn check_exclusions(
    resource: &str,
    excluded: &EndpointExclusions,
    applied: bool,
    uri: &str,
) -> Result<()> {
    if !applied {
        return Err(
            anyhow::Error::new(DirectoryExclusionsUnsupported).context(format!(
                "directory did not acknowledge the exclusions in the lookup for {resource}"
            )),
        );
    }
    if let Some(reason) = excluded.exclusion_reason(uri) {
        anyhow::bail!(
            "directory acknowledged the exclusions in the lookup for {resource}, \
             but the endpoint it returned is {reason}"
        );
    }
    Ok(())
}

/// Map a mutating RPC's `tonic::Status`, preserving the code in the message.
///
/// A bare `"gRPC call failed"` hides whether the directory was unreachable
/// (transient) or rejected the request permanently. Permanent rejections
/// are typed so a caller retrying a mutation (e.g. the presence loop) can stop
/// rather than spin forever:
/// - `AlreadyExists` → [`DirectoryLeaseConflict`] (the lease was superseded);
/// - `InvalidArgument` → [`DirectoryInvalidArgument`] (malformed request);
/// - `PermissionDenied` → [`DirectoryPermissionDenied`] (a permanent decision:
///   peer not authorized, namespace / trust domain not allowlisted, or a gRPC
///   service name *pinned* to another gear by the ownership map).
///
/// Every other code stays an opaque, transient-by-default error (code kept in
/// the message) and is retried:
/// - `Unauthenticated` — a stale or rotated token is valid again on the next
///   attempt, so a retry recovers what the permanent sentinel would strand;
/// - `FailedPrecondition` — a *recoverable* gRPC service-name conflict (the name
///   is merely currently advertised by another gear and frees up when it
///   deregisters), retried rather than mislabeled as a permanent denial;
/// - the transport-level transient codes (`Unavailable`, …).
fn call_error(op: &str, status: &tonic::Status) -> anyhow::Error {
    match status.code() {
        tonic::Code::AlreadyExists => DirectoryLeaseConflict.into(),
        tonic::Code::InvalidArgument => {
            DirectoryInvalidArgument::new(status.message().to_owned()).into()
        }
        tonic::Code::PermissionDenied => {
            DirectoryPermissionDenied::new(status.message().to_owned()).into()
        }
        code => anyhow::anyhow!("directory {op} failed: gRPC {code:?}: {}", status.message()),
    }
}

/// Profile 2 metadata associating a registration with a supervised process.
pub const CHILD_INCARNATION_HEADER: &str = "x-toolkit-child-incarnation";

/// gRPC client for Directory API
///
/// This client connects to a remote `DirectoryService` via gRPC and provides
/// typed access to service discovery functionality. It includes:
/// - Configurable timeouts and retries via transport stack
/// - Automatic proto ↔ domain type conversions
/// - Distributed tracing and metrics
/// - Platform-plane credential attachment via an [`InternalAuthInterceptor`]
///   (defaults to attaching nothing; supply one via the `*_with_interceptor`
///   constructors for Profile-3 / shared-secret deployments)
pub struct DirectoryGrpcClient {
    inner: DirectoryServiceClient<AuthedChannel>,
    child_incarnation: Option<uuid::Uuid>,
}

impl DirectoryGrpcClient {
    /// Associate registration RPCs with a locally supervised process.
    #[must_use]
    pub fn with_child_incarnation(mut self, incarnation: uuid::Uuid) -> Self {
        self.child_incarnation = Some(incarnation);
        self
    }

    /// Connect to a directory service using default configuration with retries.
    ///
    /// Uses exponential backoff retry logic for reliable connection establishment.
    /// This is the recommended method for `OoP` gears connecting to the master host.
    ///
    /// # Errors
    /// It will return an error when it fails
    pub async fn connect(uri: impl Into<String>) -> Result<Self> {
        let cfg = GrpcClientConfig::new("directory");
        Self::connect_with_retry(uri, &cfg).await
    }

    /// Connect with default configuration + retries, attaching `interceptor`'s
    /// platform-plane credential to every outbound call.
    ///
    /// This is the Profile-3 / shared-secret entry point: the interceptor is
    /// typically built from a
    /// [`ServiceAccountTokenReader`](toolkit_transport_grpc::ServiceAccountTokenReader)
    /// (rotating SA token) or
    /// [`InternalAuthInterceptor::from_token`] (static shared secret).
    ///
    /// # Errors
    /// It will return an error when it fails
    pub async fn connect_with_interceptor(
        uri: impl Into<String>,
        interceptor: InternalAuthInterceptor,
    ) -> Result<Self> {
        let cfg = GrpcClientConfig::new("directory");
        let channel: Channel = connect_with_retry(uri, &cfg).await?;
        Ok(Self::from_channel_with_interceptor(channel, interceptor))
    }

    /// Create a directory client with a **lazily-connecting** channel.
    ///
    /// Performs **no** eager connection: the channel connects on the first RPC
    /// and transparently reconnects on failure. This is the eventual-readiness
    /// entry point (`cpt-cf-adr-eventual-readiness`) for `OoP` bootstrap — the
    /// process starts even when the `DirectoryService` is not yet reachable, and
    /// the presence loop's backoff retry absorbs the startup window instead of
    /// the process crashing (which would offload retries onto a k8s
    /// `CrashLoopBackOff`).
    ///
    /// # Runtime context
    /// Must be called from within a Tokio runtime context: building the lazy
    /// channel initialises the hyper reactor. Calling it outside a runtime
    /// returns an error rather than panicking (it still does not connect).
    ///
    /// # Errors
    /// Returns an error if called outside a Tokio runtime context, or if `uri`
    /// is malformed — never for an unreachable peer.
    pub fn connect_lazy(uri: impl Into<String>) -> Result<Self> {
        let cfg = GrpcClientConfig::new("directory");
        let channel: Channel = connect_lazy(uri, &cfg)?;
        Ok(Self::from_channel(channel))
    }

    /// Create a directory client with a **lazily-connecting** channel, attaching
    /// `interceptor`'s platform-plane credential to every outbound call.
    ///
    /// The lazy counterpart of [`connect_with_interceptor`](Self::connect_with_interceptor);
    /// see [`connect_lazy`](Self::connect_lazy) for the connection semantics.
    /// The URI is validated before `interceptor` is consumed, so the credential
    /// is only moved into the client on success.
    ///
    /// # Errors
    /// Returns an error only if `uri` is malformed — never for an unreachable
    /// peer.
    pub fn connect_lazy_with_interceptor(
        uri: impl Into<String>,
        interceptor: InternalAuthInterceptor,
    ) -> Result<Self> {
        let cfg = GrpcClientConfig::new("directory");
        // Validate the URI (build the channel) before consuming `interceptor`.
        let channel: Channel = connect_lazy(uri, &cfg)?;
        Ok(Self::from_channel_with_interceptor(channel, interceptor))
    }

    /// Connect to a directory service with custom configuration and retry logic.
    ///
    /// Uses exponential backoff based on `cfg.max_retries`, `cfg.base_backoff`,
    /// and `cfg.max_backoff` settings.
    ///
    /// # Errors
    /// It will return an error when it fails
    pub async fn connect_with_retry(
        uri: impl Into<String>,
        cfg: &GrpcClientConfig,
    ) -> Result<Self> {
        let channel: Channel = connect_with_retry(uri, cfg).await?;
        Ok(Self::from_channel(channel))
    }

    /// Connect to a directory service without retry logic.
    ///
    /// This method attempts a single connection. Use `connect` or `connect_with_retry`
    /// for production scenarios where the directory service may not be immediately available.
    ///
    /// # Errors
    /// It will return an error when it fails
    pub async fn connect_no_retry(uri: impl Into<String>, cfg: &GrpcClientConfig) -> Result<Self> {
        let uri_string = uri.into();
        toolkit_transport_grpc::client::refuse_https_without_tls(&uri_string)?;

        // Create endpoint with timeouts from config
        let endpoint = tonic::transport::Endpoint::from_shared(uri_string)?
            .connect_timeout(cfg.connect_timeout)
            .timeout(cfg.rpc_timeout);

        // Connect to the service
        let channel = endpoint.connect().await?;

        if cfg.enable_tracing {
            tracing::debug!(
                service_name = cfg.service_name,
                connect_timeout_ms = cfg.connect_timeout.as_millis(),
                rpc_timeout_ms = cfg.rpc_timeout.as_millis(),
                "directory gRPC client connected"
            );
        }

        Ok(Self::from_channel(channel))
    }

    /// Create from an existing channel (useful for testing or custom setup).
    ///
    /// Attaches no platform-plane credential; use
    /// [`from_channel_with_interceptor`](Self::from_channel_with_interceptor)
    /// to attach one.
    #[must_use]
    pub fn from_channel(channel: Channel) -> Self {
        Self::from_channel_with_interceptor(channel, InternalAuthInterceptor::disabled())
    }

    /// Create from an existing channel, attaching `interceptor`'s platform-plane
    /// credential to every outbound call.
    #[must_use]
    pub fn from_channel_with_interceptor(
        channel: Channel,
        interceptor: InternalAuthInterceptor,
    ) -> Self {
        Self {
            inner: DirectoryServiceClient::with_interceptor(channel, interceptor),
            child_incarnation: None,
        }
    }
}

#[async_trait]
impl DirectoryClient for DirectoryGrpcClient {
    async fn resolve_grpc_service(&self, service_name: &str) -> Result<ServiceEndpoint> {
        let mut client = self.inner.clone();
        let request = tonic::Request::new(ResolveGrpcServiceRequest {
            service_name: service_name.to_owned(),
            exclude_uris: Vec::new(),
        });

        let started = Instant::now();
        let response = client.resolve_grpc_service(request).await.map_err(|e| {
            scope_required(service_name, &e)
                .unwrap_or_else(|| lookup_error(&format!("service {service_name}"), &e))
        })?;

        let proto = response.into_inner();
        resolved_endpoint(
            proto.endpoint_uri,
            started,
            proto.route_valid_for_ms,
            service_name,
        )
    }

    async fn resolve_rest_service(&self, gear_name: &str) -> Result<ServiceEndpoint> {
        let mut client = self.inner.clone();
        let request = tonic::Request::new(ResolveRestServiceRequest {
            gear_name: gear_name.to_owned(),
            exclude_uris: Vec::new(),
        });

        let started = Instant::now();
        let response = client
            .resolve_rest_service(request)
            .await
            .map_err(|e| lookup_error(&format!("gear {gear_name}"), &e))?;

        let proto = response.into_inner();
        resolved_endpoint(
            proto.endpoint_uri,
            started,
            proto.route_valid_for_ms,
            gear_name,
        )
    }

    async fn resolve_grpc_service_excluding(
        &self,
        service_name: &str,
        excluded: &EndpointExclusions,
    ) -> Result<ServiceEndpoint> {
        let mut client = self.inner.clone();
        let resource = format!("alternative endpoint for service {service_name}");
        let request = tonic::Request::new(ResolveGrpcServiceRequest {
            service_name: service_name.to_owned(),
            exclude_uris: excluded.uris().to_vec(),
        });

        let started = Instant::now();
        let proto = client
            .resolve_grpc_service(request)
            .await
            .map_err(|e| {
                scope_required(service_name, &e)
                    .unwrap_or_else(|| filtered_lookup_error(&resource, &e))
            })?
            .into_inner();
        check_exclusions(
            &resource,
            excluded,
            proto.exclusions_applied,
            &proto.endpoint_uri,
        )?;
        resolved_endpoint(
            proto.endpoint_uri,
            started,
            proto.route_valid_for_ms,
            &resource,
        )
    }

    async fn resolve_rest_service_excluding(
        &self,
        gear_name: &str,
        excluded: &EndpointExclusions,
    ) -> Result<ServiceEndpoint> {
        let mut client = self.inner.clone();
        let resource = format!("alternative endpoint for gear {gear_name}");
        let request = tonic::Request::new(ResolveRestServiceRequest {
            gear_name: gear_name.to_owned(),
            exclude_uris: excluded.uris().to_vec(),
        });

        let started = Instant::now();
        let proto = client
            .resolve_rest_service(request)
            .await
            .map_err(|e| filtered_lookup_error(&resource, &e))?
            .into_inner();
        check_exclusions(
            &resource,
            excluded,
            proto.exclusions_applied,
            &proto.endpoint_uri,
        )?;
        resolved_endpoint(
            proto.endpoint_uri,
            started,
            proto.route_valid_for_ms,
            &resource,
        )
    }

    async fn list_instances(&self, gear: &str) -> Result<Vec<ServiceInstanceInfo>> {
        let mut client = self.inner.clone();
        let request = tonic::Request::new(ListInstancesRequest {
            gear_name: gear.to_owned(),
            match_labels: std::collections::HashMap::new(),
            all_gears: false,
        });

        let started = Instant::now();
        let response = client
            .list_instances(request)
            .await
            .map_err(|e| lookup_error(&format!("instances of gear {gear}"), &e))?;

        let instances = response
            .into_inner()
            .instances
            .into_iter()
            .map(|proto| proto_instance_to_domain(proto, started))
            .collect();

        Ok(instances)
    }

    async fn resolve_by_labels(
        &self,
        gear: &str,
        selector: &LabelSelector,
    ) -> Result<Vec<ServiceInstanceInfo>> {
        // Push the selector server-side so the directory returns only matching
        // instances. Every `list_instances` response is spec-free (only the
        // `openapi_spec_hash` rides along; the document is fetched from the
        // instance's `/.well-known/openapi.json`), so an empty (match-all)
        // selector never leaks a full OpenAPI document over the wire.
        //
        // cancel-safe: the single await is the unary `list_instances` RPC, which
        // precedes any local state change; cancelling it just drops the in-flight
        // response and leaves nothing partially applied.
        let mut client = self.inner.clone();
        let match_labels = selector
            .match_labels
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let request = tonic::Request::new(ListInstancesRequest {
            gear_name: gear.to_owned(),
            match_labels,
            all_gears: false,
        });

        let started = Instant::now();
        let response = client
            .list_instances(request)
            .await
            .map_err(|e| lookup_error(&format!("instances of gear {gear}"), &e))?;

        let instances = response
            .into_inner()
            .instances
            .into_iter()
            .map(|proto| proto_instance_to_domain(proto, started))
            .filter(|i| selector.matches(&i.labels))
            .collect();

        Ok(instances)
    }

    async fn resolve_instances(
        &self,
        selector: &LabelSelector,
    ) -> Result<Vec<ServiceInstanceInfo>> {
        // cancel-safe: the single await is a read-only unary RPC.
        validate_cross_gear_selector(selector)?;
        let mut client = self.inner.clone();
        let request = tonic::Request::new(ListInstancesRequest {
            gear_name: String::new(),
            match_labels: selector.match_labels.clone().into_iter().collect(),
            all_gears: true,
        });

        let started = Instant::now();
        let response =
            client
                .list_instances(request)
                .await
                .map_err(|status| match status.code() {
                    // The selector already passed the rules a supporting
                    // directory applies. An older one ignores `all_gears` and
                    // rejects the empty gear name.
                    tonic::Code::InvalidArgument | tonic::Code::Unimplemented => {
                        DirectoryUnsupported::new("cross-gear instance lookup").into()
                    }
                    _ => lookup_error("instances across gears", &status),
                })?;

        Ok(response
            .into_inner()
            .instances
            .into_iter()
            .map(|proto| proto_instance_to_domain(proto, started))
            .filter(|instance| selector.matches(&instance.labels))
            .collect())
    }

    async fn list_all_instances(&self) -> Result<Vec<ServiceInstanceInfo>> {
        let mut client = self.inner.clone();
        let started = Instant::now();
        let response = client
            .list_all_instances(tonic::Request::new(ListAllInstancesRequest {}))
            .await
            .map_err(|e| lookup_error("all instances", &e))?;

        let instances = response
            .into_inner()
            .instances
            .into_iter()
            .map(|proto| proto_instance_to_domain(proto, started).without_labels())
            .collect();

        Ok(instances)
    }

    async fn register_with_lease(&self, info: RegisterInstanceInfo) -> Result<RegisterAck> {
        let mut client = self.inner.clone();

        // Convert gRPC service endpoints
        let grpc_services = info
            .grpc_services
            .into_iter()
            .map(|(name, ep)| GrpcServiceEndpoint {
                service_name: name,
                endpoint_uri: ep.uri,
            })
            .collect();

        let req = RegisterInstanceRequest {
            gear_name: info.gear,
            instance_id: info.instance_id,
            grpc_services,
            version: info.version.unwrap_or_default(),
            rest_endpoint_uri: info.rest_endpoint.map(|ep| ep.uri),
            labels: info.labels.into_iter().collect(),
            reported_state: info.reported_state.map(reported_to_proto),
            openapi_spec_hash: info.openapi_spec_hash,
            session_id: info.session_id.to_string(),
            lease: info.lease.map(lease_to_proto),
        };

        let mut req = tonic::Request::new(req);
        if let Some(incarnation) = self.child_incarnation {
            req.metadata_mut()
                .insert(CHILD_INCARNATION_HEADER, incarnation.to_string().parse()?);
        }
        let response = client
            .register_instance(req)
            .await
            .map_err(|e| call_error("register_instance", &e))?
            .into_inner();
        let lease = response
            .lease
            .ok_or_else(|| anyhow::anyhow!("directory omitted the registration lease"))?;
        let session_id = uuid::Uuid::parse_str(&lease.session_id)?;
        let lease_id = uuid::Uuid::parse_str(&lease.lease_id)?;
        anyhow::ensure!(
            session_id == info.session_id && lease.generation > 0 && !lease_id.is_nil(),
            "directory returned an invalid registration lease"
        );
        let lease_ttl_ms = response.lease_ttl_ms;
        Ok(RegisterAck {
            lease: RegistrationLease {
                session_id,
                generation: lease.generation,
                lease_id,
            },
            lease_ttl: (lease_ttl_ms > 0).then(|| Duration::from_millis(lease_ttl_ms)),
        })
    }

    async fn deregister_instance(
        &self,
        gear: &str,
        instance_id: &str,
        lease: RegistrationLease,
    ) -> Result<()> {
        let mut client = self.inner.clone();

        let req = DeregisterInstanceRequest {
            gear_name: gear.to_owned(),
            instance_id: instance_id.to_owned(),
            lease: Some(lease_to_proto(lease)),
        };

        client
            .deregister_instance(tonic::Request::new(req))
            .await
            .map_err(|e| mutation_error("deregister_instance", gear, instance_id, &e))?;

        Ok(())
    }

    async fn heartbeat(
        &self,
        gear: &str,
        instance_id: &str,
        lease: RegistrationLease,
        reported: Option<ReportedState>,
    ) -> Result<()> {
        let mut client = self.inner.clone();

        let req = HeartbeatRequest {
            gear_name: gear.to_owned(),
            instance_id: instance_id.to_owned(),
            lease: Some(lease_to_proto(lease)),
            reported_state: reported.map(reported_to_proto),
        };

        client
            .heartbeat(tonic::Request::new(req))
            .await
            .map_err(|e| heartbeat_error(gear, instance_id, &e))?;

        Ok(())
    }
}

/// Map a `Heartbeat` RPC's `tonic::Status` onto the typed sentinels.
///
/// A heartbeat for an instance the directory does not know returns `NotFound`;
/// the client surfaces it as [`DirectoryNotFound`] so the presence
/// loop re-registers after one heartbeat instead of waiting on a self-heal
/// timer. Every other status falls through to [`call_error`].
fn heartbeat_error(gear: &str, instance_id: &str, status: &tonic::Status) -> anyhow::Error {
    mutation_error("heartbeat", gear, instance_id, status)
}

fn mutation_error(
    op: &str,
    gear: &str,
    instance_id: &str,
    status: &tonic::Status,
) -> anyhow::Error {
    if status.code() == tonic::Code::NotFound {
        return DirectoryNotFound::new(format!("instance {gear}/{instance_id}")).into();
    }
    call_error(op, status)
}

fn resolved_endpoint(
    uri: String,
    started: Instant,
    remaining_ms: Option<u64>,
    resource: &str,
) -> Result<ServiceEndpoint> {
    let cutoff = route_cutoff(started, remaining_ms);
    if Instant::now() >= cutoff {
        return Err(DirectoryNotFound::new(resource).into());
    }
    Ok(ServiceEndpoint::new(uri).with_route_cutoff(Some(cutoff)))
}

fn route_cutoff(started: Instant, remaining_ms: Option<u64>) -> Instant {
    started
        .checked_add(Duration::from_millis(remaining_ms.unwrap_or_default()))
        .unwrap_or(started)
}

/// Convert a proto `InstanceInfo` into the domain [`ServiceInstanceInfo`].
fn proto_instance_to_domain(proto: InstanceInfo, started: Instant) -> ServiceInstanceInfo {
    let cutoff = Some(route_cutoff(started, proto.route_valid_for_ms));
    ServiceInstanceInfo {
        gear: proto.gear_name,
        instance_id: proto.instance_id,
        endpoint: if proto.endpoint_uri.is_empty() {
            None
        } else {
            Some(ServiceEndpoint::new(proto.endpoint_uri).with_route_cutoff(cutoff))
        },
        version: if proto.version.is_empty() {
            None
        } else {
            Some(proto.version)
        },
        rest_endpoint: proto
            .rest_endpoint_uri
            .map(|uri| ServiceEndpoint::new(uri).with_route_cutoff(cutoff)),
        openapi_spec_hash: proto.openapi_spec_hash,
        // Empty from a directory that predates the field. Callers treat a
        // missing service as unavailable instead of using `endpoint`.
        grpc_services: proto
            .grpc_services
            .into_iter()
            .map(|service| {
                (
                    service.service_name,
                    ServiceEndpoint::new(service.endpoint_uri).with_route_cutoff(cutoff),
                )
            })
            .collect(),
        // Stable addressing labels cross the wire (ordering is normalized into a
        // BTreeMap for deterministic selector matching).
        labels: proto.labels.into_iter().collect::<BTreeMap<_, _>>(),
        // Live serving state so label-targeted callers can filter on health.
        state: proto_state_to_domain(proto.state),
    }
}

/// Map the proto `InstanceState` (an open enum carried as `i32`) onto the
/// domain [`InstanceState`].
///
/// `UNSPECIFIED` (a peer that never set the field, e.g. an older server) and
/// any discriminant this build does not recognise map to the non-serving
/// [`InstanceState::Unknown`] — kept distinct from
/// [`InstanceState::Registered`] so "the state is unknown" is not silently read
/// as a known pre-serving baseline. An unrecognised discriminant is logged so
/// the version skew is observable rather than swallowed.
fn proto_state_to_domain(state: i32) -> InstanceState {
    match ProtoInstanceState::try_from(state) {
        Ok(ProtoInstanceState::Ready) => InstanceState::Ready,
        Ok(ProtoInstanceState::Healthy) => InstanceState::Healthy,
        Ok(ProtoInstanceState::Quarantined) => InstanceState::Quarantined,
        Ok(ProtoInstanceState::Draining) => InstanceState::Draining,
        Ok(ProtoInstanceState::Registered) => InstanceState::Registered,
        Ok(ProtoInstanceState::Unspecified) => InstanceState::Unknown,
        Err(_) => {
            tracing::warn!(
                raw_state = state,
                "directory returned an unrecognised InstanceState discriminant; \
                 treating as Unknown (non-serving)"
            );
            InstanceState::Unknown
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_grpc_client_can_be_constructed() {
        // Smoke test to ensure types compile and connect
        let endpoint = tonic::transport::Endpoint::from_static("http://[::1]:50051");

        // We can't actually connect without a server, but we can construct the client type
        // This ensures the API is correct
        let channel_result = endpoint.connect().await;

        // It's expected to fail since there's no server, but if it does somehow succeed:
        if let Ok(channel) = channel_result {
            let _client = DirectoryGrpcClient::from_channel(channel);
        }
    }

    #[tokio::test]
    async fn from_channel_constructs_without_connecting() {
        // `connect_lazy` yields a Channel without a live server, so both the
        // default (no-credential) and interceptor-bearing constructors can be
        // exercised offline.
        let channel = Channel::from_static("http://[::1]:50051").connect_lazy();
        let _default = DirectoryGrpcClient::from_channel(channel.clone());
        let _authed = DirectoryGrpcClient::from_channel_with_interceptor(
            channel,
            InternalAuthInterceptor::disabled(),
        );
    }

    #[tokio::test]
    async fn connect_lazy_succeeds_against_unreachable_peer() {
        // The lazy constructor performs no eager connect, so an OoP gear can
        // build its directory client before the `DirectoryService` is up
        // (`cpt-cf-adr-eventual-readiness`). Nothing is listening on port 1, yet
        // both the plain and interceptor-bearing constructors return `Ok`.
        let plain = DirectoryGrpcClient::connect_lazy("http://127.0.0.1:1");
        assert!(
            plain.is_ok(),
            "connect_lazy must not eagerly connect (unreachable peer -> Ok)"
        );

        let authed = DirectoryGrpcClient::connect_lazy_with_interceptor(
            "http://127.0.0.1:1",
            InternalAuthInterceptor::disabled(),
        );
        assert!(
            authed.is_ok(),
            "connect_lazy_with_interceptor must not eagerly connect (unreachable peer -> Ok)"
        );
    }

    #[tokio::test]
    async fn connect_lazy_rejects_malformed_uri() {
        // A malformed endpoint is a static misconfiguration worth failing fast
        // on — the only error path of the lazy constructors.
        assert!(
            DirectoryGrpcClient::connect_lazy(String::new()).is_err(),
            "connect_lazy should fail on a malformed URI"
        );
        assert!(
            DirectoryGrpcClient::connect_lazy_with_interceptor(
                String::new(),
                InternalAuthInterceptor::disabled(),
            )
            .is_err(),
            "connect_lazy_with_interceptor should fail on a malformed URI"
        );
    }

    #[tokio::test]
    async fn resolve_grpc_service_through_lazy_client_errors_not_hangs() {
        // A lazy client builds against an unreachable directory; the first RPC
        // returns a lookup/call error rather than hanging (outer timeout proves
        // non-hang; nothing is listening on port 1).
        let client =
            DirectoryGrpcClient::connect_lazy("http://127.0.0.1:1").expect("lazy build ok");
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.resolve_grpc_service(crate::DIRECTORY_SERVICE_NAME),
        )
        .await;
        assert!(
            outcome.is_ok(),
            "resolve_grpc_service through a lazy client must not hang against an unreachable peer"
        );
        assert!(
            outcome.unwrap().is_err(),
            "resolve_grpc_service against an unreachable directory must return Err"
        );
    }

    #[test]
    fn exhausted_grants_from_delayed_rest_and_grpc_replies_are_absent() {
        let started = Instant::now()
            .checked_sub(Duration::from_millis(10))
            .unwrap();
        for resource in ["gear billing", "service billing.Svc"] {
            let error = resolved_endpoint("http://worker".to_owned(), started, Some(5), resource)
                .unwrap_err();
            assert!(error.is::<DirectoryNotFound>());
        }
    }

    /// The resolve messages as they were before exclusions were added.
    #[derive(Clone, PartialEq, prost::Message)]
    struct LegacyResolveRequest {
        #[prost(string, tag = "1")]
        name: String,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    struct LegacyResolveResponse {
        #[prost(string, tag = "1")]
        endpoint_uri: String,
        #[prost(uint64, optional, tag = "2")]
        route_valid_for_ms: Option<u64>,
    }

    #[test]
    fn resolve_messages_stay_wire_compatible_with_legacy_peers() {
        use crate::{ResolveGrpcServiceResponse, ResolveRestServiceResponse};
        use prost::Message;

        // Old client, new server: no exclusions are requested, and an ordinary
        // request from a new client is the same bytes.
        let old = LegacyResolveRequest {
            name: "worker".to_owned(),
        }
        .encode_to_vec();
        let rest = ResolveRestServiceRequest::decode(old.as_slice()).unwrap();
        let grpc = ResolveGrpcServiceRequest::decode(old.as_slice()).unwrap();
        assert!(rest.exclude_uris.is_empty());
        assert!(grpc.exclude_uris.is_empty());
        assert_eq!(rest.encode_to_vec(), old);
        assert_eq!(grpc.encode_to_vec(), old);

        // New client, old server: a route lifetime is not an acknowledgement.
        let legacy = LegacyResolveResponse {
            endpoint_uri: "http://worker:8080".to_owned(),
            route_valid_for_ms: Some(1),
        };
        let bytes = legacy.encode_to_vec();
        let rest = ResolveRestServiceResponse::decode(bytes.as_slice()).unwrap();
        let grpc = ResolveGrpcServiceResponse::decode(bytes.as_slice()).unwrap();
        assert_eq!(rest.route_valid_for_ms, Some(1));
        assert_eq!(grpc.route_valid_for_ms, Some(1));
        assert!(!rest.exclusions_applied);
        assert!(!grpc.exclusions_applied);

        // An old reader skips the acknowledgement and keeps the lifetime.
        for acknowledged in [
            ResolveRestServiceResponse {
                exclusions_applied: true,
                ..rest
            }
            .encode_to_vec(),
            ResolveGrpcServiceResponse {
                exclusions_applied: true,
                ..grpc
            }
            .encode_to_vec(),
        ] {
            assert_eq!(
                LegacyResolveResponse::decode(acknowledged.as_slice()).unwrap(),
                legacy
            );
        }
    }

    #[test]
    fn filtered_responses_need_an_acknowledgement_and_an_allowed_endpoint() {
        let excluded = EndpointExclusions::new(["http://failed:8080"]).unwrap();
        let check = |applied, uri| check_exclusions("gear a", &excluded, applied, uri);

        assert!(check(true, "http://other:8080").is_ok());

        let unacknowledged = check(false, "http://other:8080").unwrap_err();
        assert!(unacknowledged.is::<DirectoryExclusionsUnsupported>());
        assert!(unacknowledged.to_string().contains("gear a"));

        // The server supports exclusions and did not say that nothing is left,
        // so neither sentinel applies.
        for (uri, reason) in [
            ("http://failed:8080", "is excluded"),
            ("http://FAILED:8080/", "is excluded"),
            ("", "is not an absolute http(s) URI"),
            ("http://other:", "is not an absolute http(s) URI"),
        ] {
            let error = check(true, uri).unwrap_err();
            assert!(!error.is::<DirectoryExclusionsUnsupported>(), "{error:?}");
            assert!(!error.is::<DirectoryNotFound>(), "{error:?}");
            let message = error.to_string();
            assert!(message.contains("gear a"), "{message}");
            assert!(message.ends_with(reason), "{message}");
        }
    }

    #[test]
    fn a_filtered_lookup_failure_keeps_its_type_and_server_message() {
        type IsExpected = fn(&anyhow::Error) -> bool;
        let cases: [(tonic::Status, IsExpected); 4] = [
            (tonic::Status::unimplemented("reason"), |e| {
                e.is::<DirectoryExclusionsUnsupported>()
            }),
            (tonic::Status::unavailable("reason"), |e| {
                e.is::<DirectoryUnavailable>()
            }),
            (tonic::Status::invalid_argument("reason"), |e| {
                e.is::<DirectoryInvalidArgument>()
            }),
            // Lookups have no sentinel for a denial.
            (tonic::Status::permission_denied("reason"), |e| {
                e.to_string().contains("PermissionDenied") && !e.is::<DirectoryPermissionDenied>()
            }),
        ];
        for (status, is_expected) in cases {
            let error = filtered_lookup_error("gear a", &status);
            assert!(is_expected(&error), "{status:?} became {error:?}");
            assert!(!error.is::<DirectoryNotFound>(), "{error:?}");
            assert_eq!(
                error.is::<DirectoryExclusionsUnsupported>(),
                status.code() == tonic::Code::Unimplemented
            );
            assert!(error.to_string().contains("reason"), "{error}");
        }

        let unsupported = filtered_lookup_error("gear a", &tonic::Status::unimplemented("no"));
        assert!(unsupported.to_string().contains("gear a"));
        let absent = filtered_lookup_error("gear a", &tonic::Status::not_found("no"));
        assert!(absent.is::<DirectoryNotFound>());
    }

    #[test]
    fn proto_instance_maps_all_fields_to_domain() {
        let proto = InstanceInfo {
            gear_name: "calc".to_owned(),
            instance_id: "calc-1".to_owned(),
            endpoint_uri: "http://calc:8080".to_owned(),
            version: "1.2.3".to_owned(),
            rest_endpoint_uri: Some("http://calc:8080".to_owned()),
            openapi_spec_hash: Some("1a2b3c4d5e6f7a8b".to_owned()),
            labels: [("shard".to_owned(), "7".to_owned())].into_iter().collect(),
            state: ProtoInstanceState::Healthy as i32,
            route_valid_for_ms: Some(1_000),
            grpc_services: vec![GrpcServiceEndpoint {
                service_name: "calc.v1.Calc".to_owned(),
                endpoint_uri: "http://calc:9000".to_owned(),
            }],
        };
        let started = Instant::now();
        let domain = proto_instance_to_domain(proto, started);
        // Each service keeps its own endpoint and shares the record's cutoff.
        assert_eq!(domain.grpc_services.len(), 1);
        let (service, endpoint) = &domain.grpc_services[0];
        assert_eq!(service, "calc.v1.Calc");
        assert_eq!(endpoint.uri, "http://calc:9000");
        assert_eq!(
            endpoint.route_valid_until,
            Some(started + Duration::from_secs(1))
        );
        assert_eq!(domain.gear, "calc");
        assert_eq!(domain.state, InstanceState::Healthy);
        assert_eq!(domain.instance_id, "calc-1");
        assert_eq!(
            domain.endpoint.as_ref().map(|e| e.uri.as_str()),
            Some("http://calc:8080")
        );
        assert_eq!(domain.version.as_deref(), Some("1.2.3"));
        assert_eq!(
            domain.rest_endpoint.map(|e| e.uri),
            Some("http://calc:8080".to_owned())
        );
        // Enumeration is spec-free: only the hash crosses the wire.
        assert_eq!(
            domain.openapi_spec_hash.as_deref(),
            Some("1a2b3c4d5e6f7a8b")
        );
        // Labels cross the wire and land in a BTreeMap for deterministic matching.
        assert_eq!(domain.labels.get("shard"), Some(&"7".to_owned()));
    }

    #[test]
    fn proto_instance_maps_empty_version_to_none() {
        let proto = InstanceInfo {
            gear_name: "worker".to_owned(),
            instance_id: "worker-1".to_owned(),
            endpoint_uri: "http://worker:7000".to_owned(),
            version: String::new(),
            rest_endpoint_uri: None,
            openapi_spec_hash: None,
            labels: std::collections::HashMap::new(),
            state: ProtoInstanceState::Unspecified as i32,
            route_valid_for_ms: Some(1_000),
            grpc_services: Vec::new(),
        };
        let domain = proto_instance_to_domain(proto, Instant::now());
        // A non-empty proto endpoint_uri maps to `Some`.
        assert_eq!(
            domain.endpoint.as_ref().map(|e| e.uri.as_str()),
            Some("http://worker:7000")
        );
        // An empty proto version string maps to `None` rather than an empty string.
        assert!(domain.version.is_none());
        assert!(domain.rest_endpoint.is_none());
        assert!(domain.openapi_spec_hash.is_none());
        assert!(domain.labels.is_empty());
        // An unset proto state (`UNSPECIFIED`) maps to the non-serving Unknown
        // sentinel — distinct from the pre-serving Registered baseline.
        assert_eq!(domain.state, InstanceState::Unknown);
        assert!(!domain.state.is_serving());
    }

    #[test]
    fn proto_instance_maps_empty_endpoint_to_none() {
        // proto3 carries an absent primary endpoint as an empty string; it must
        // map back to `None`, not an empty-URI sentinel a dialer could mistake
        // for a real address.
        let proto = InstanceInfo {
            gear_name: "grpc-only".to_owned(),
            instance_id: "g-1".to_owned(),
            endpoint_uri: String::new(),
            version: String::new(),
            rest_endpoint_uri: None,
            openapi_spec_hash: None,
            labels: std::collections::HashMap::new(),
            state: ProtoInstanceState::Ready as i32,
            route_valid_for_ms: Some(1_000),
            grpc_services: Vec::new(),
        };
        let domain = proto_instance_to_domain(proto, Instant::now());
        assert!(
            domain.endpoint.is_none(),
            "an empty proto endpoint_uri must map to None"
        );
    }

    /// The messages as generated before `all_gears` and `grpc_services`.
    #[derive(Clone, PartialEq, prost::Message)]
    struct LegacyListInstancesRequest {
        #[prost(string, tag = "1")]
        gear_name: String,
        #[prost(map = "string, string", tag = "2")]
        match_labels: std::collections::HashMap<String, String>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    struct LegacyInstanceInfo {
        #[prost(string, tag = "1")]
        gear_name: String,
        #[prost(string, tag = "3")]
        endpoint_uri: String,
        #[prost(uint64, optional, tag = "10")]
        route_valid_for_ms: Option<u64>,
    }

    #[test]
    fn wire_messages_stay_compatible_with_older_peers() {
        use prost::Message;

        // An old client's named request keeps its meaning on a new directory.
        let old_request = LegacyListInstancesRequest {
            gear_name: "billing".to_owned(),
            match_labels: [("shard".to_owned(), "7".to_owned())].into(),
        };
        let decoded = ListInstancesRequest::decode(old_request.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded.gear_name, "billing");
        assert!(!decoded.all_gears);

        // An old directory reads a cross-gear request as one without a gear
        // name, which it rejects.
        let new_request = ListInstancesRequest {
            gear_name: String::new(),
            match_labels: [("shard".to_owned(), "7".to_owned())].into(),
            all_gears: true,
        };
        let seen =
            LegacyListInstancesRequest::decode(new_request.encode_to_vec().as_slice()).unwrap();
        assert!(seen.gear_name.is_empty());

        // Field 10 keeps carrying the route lifetime for old readers.
        let info = InstanceInfo {
            gear_name: "billing".to_owned(),
            endpoint_uri: "http://billing:9000".to_owned(),
            route_valid_for_ms: Some(1_234),
            grpc_services: vec![GrpcServiceEndpoint {
                service_name: "billing.v1.Billing".to_owned(),
                endpoint_uri: "http://billing:9000".to_owned(),
            }],
            ..Default::default()
        };
        let old_info = LegacyInstanceInfo::decode(info.encode_to_vec().as_slice()).unwrap();
        assert_eq!(old_info.route_valid_for_ms, Some(1_234));
        assert_eq!(old_info.endpoint_uri, "http://billing:9000");

        // A new client reads an old record as one without service endpoints.
        let restored = InstanceInfo::decode(old_info.encode_to_vec().as_slice()).unwrap();
        let domain = proto_instance_to_domain(restored, Instant::now());
        assert!(domain.endpoint.is_some());
        assert!(domain.grpc_services.is_empty());
    }

    #[test]
    fn proto_state_unspecified_and_unrecognised_map_to_unknown() {
        // `UNSPECIFIED` (peer never set the field) and any discriminant this
        // build does not know (e.g. a newer server) both collapse to the
        // non-serving Unknown sentinel rather than being read as Registered.
        assert_eq!(
            proto_state_to_domain(ProtoInstanceState::Unspecified as i32),
            InstanceState::Unknown
        );
        assert_eq!(proto_state_to_domain(9999), InstanceState::Unknown);
        assert!(!proto_state_to_domain(9999).is_serving());

        // Known discriminants still map through unchanged.
        assert_eq!(
            proto_state_to_domain(ProtoInstanceState::Registered as i32),
            InstanceState::Registered
        );
        assert_eq!(
            proto_state_to_domain(ProtoInstanceState::Healthy as i32),
            InstanceState::Healthy
        );
    }

    #[test]
    fn lookup_error_keeps_unavailable_distinct_from_not_found() {
        let error = lookup_error("gear a", &tonic::Status::unavailable("untrusted clock"));
        assert!(!error.is::<DirectoryNotFound>());
        let unavailable = error.downcast_ref::<DirectoryUnavailable>().unwrap();
        assert!(unavailable.message.contains("gear a"));
        assert!(unavailable.message.contains("untrusted clock"));
    }

    #[test]
    fn call_error_types_invalid_argument_as_permanent() {
        let err = call_error(
            "register_instance",
            &tonic::Status::invalid_argument("bad label"),
        );
        assert!(
            err.downcast_ref::<DirectoryInvalidArgument>().is_some(),
            "InvalidArgument must map to the typed permanent DirectoryInvalidArgument"
        );
    }

    #[test]
    fn call_error_types_permission_denied_as_permanent() {
        // A true authorization decision (peer not authorized, or namespace /
        // trust domain not allowlisted) is permanent, so the presence loop stops
        // retrying.
        let err = call_error(
            "register_instance",
            &tonic::Status::permission_denied("peer not authorized"),
        );
        assert!(
            err.downcast_ref::<DirectoryPermissionDenied>().is_some(),
            "PermissionDenied must map to the typed permanent DirectoryPermissionDenied"
        );
    }

    #[test]
    fn call_error_keeps_transient_codes_opaque() {
        // Transient codes stay untyped (code preserved in the message) so the
        // presence loop keeps retrying:
        // - `Unauthenticated` — a stale/rotated credential must not collapse to
        //   the permanent sentinel;
        // - `FailedPrecondition` — a recoverable gRPC service-name conflict must
        //   not be mislabeled as a permanent authorization denial.
        for status in [
            tonic::Status::unavailable("connection reset"),
            tonic::Status::unauthenticated("invalid internal token"),
            tonic::Status::failed_precondition("service name already owned by another gear"),
        ] {
            let err = call_error("heartbeat", &status);
            assert!(err.downcast_ref::<DirectoryInvalidArgument>().is_none());
            assert!(
                err.downcast_ref::<DirectoryPermissionDenied>().is_none(),
                "{:?} must stay transient/retryable, not map to DirectoryPermissionDenied",
                status.code()
            );
            assert!(err.to_string().contains(&format!("{:?}", status.code())));
        }
    }
}
