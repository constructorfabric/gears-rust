//! Directory-driven reverse-proxy sync (embedded edge).
//!
//! When `gateway_proxy.enabled`, the api-gateway becomes a `DirectoryService`
//! consumer: a background task periodically enumerates every registered gear
//! instance (`list_all_instances`) and keeps a
//! [`ProxyRegistry`](toolkit_gateway::ProxyRegistry) in sync so the
//! [`Forwarder`](toolkit_gateway::Forwarder) can reverse-proxy each gear's
//! public routes to its pod.
//!
//! Discovery is **pull-based**: each poll rebuilds the desired set of gear
//! *instances* from the directory and reconciles it against the currently
//! registered instances in a single batched apply (one router rebuild per
//! poll) — registering/refreshing present instances and deregistering ones that
//! have disappeared. This makes the edge self-correcting: a missed registration
//! or a gear restart is reconciled on the next tick.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use cf_system_sdks::directory::{DirectoryClient, InstanceState, ServiceInstanceInfo};
use futures_util::StreamExt;
use tokio_util::sync::CancellationToken;
use toolkit_gateway::{
    DirectoryRoute, Endpoint, GatewayError, GatewayProvider, GearInstance, GearName, InstanceSpec,
    OpenApiSpec,
};
use toolkit_security::tls::redact_endpoint;

/// Fetches a gear's `OpenAPI` document directly from the instance that serves
/// it, so the directory never has to carry the document (ADR-0011).
///
/// Behind a trait so the directory-sync loop can be driven with a fake fetcher
/// in tests (the real one makes an outbound HTTP request).
#[async_trait]
pub trait SpecFetcher: Send + Sync {
    /// Fetch the document served at `{rest_endpoint_uri}/.well-known/openapi.json`.
    async fn fetch(&self, rest_endpoint_uri: &str) -> anyhow::Result<Bytes>;
}

/// [`SpecFetcher`] backed by a [`toolkit_http::HttpClient`].
pub struct HttpSpecFetcher {
    client: toolkit_http::HttpClient,
}

impl HttpSpecFetcher {
    /// Build a fetcher with a dedicated client: a short per-request timeout and
    /// a 1 MiB body cap (the `OpenAPI` document bound) and no retries — a failed
    /// fetch is simply retried on the next directory poll. With the process
    /// TLS settings, the client uses the process client bundle and the
    /// transport rules of `tls.between_processes` (ADR-0013): the instances are
    /// other processes.
    ///
    /// # Errors
    /// Returns an error if the underlying HTTP client cannot be built.
    pub fn new(
        client_tls: Option<&toolkit_contract::runtime::tls::ClientTlsContext>,
    ) -> anyhow::Result<Self> {
        let builder =
            toolkit_http::HttpClientBuilder::with_config(toolkit_http::HttpClientConfig::minimal());
        let client = match client_tls {
            Some(tls) => tls.configure_http_client(builder),
            None => builder,
        }
        .build()?;
        Ok(Self { client })
    }
}

#[async_trait]
impl SpecFetcher for HttpSpecFetcher {
    async fn fetch(&self, rest_endpoint_uri: &str) -> anyhow::Result<Bytes> {
        let base = rest_endpoint_uri.trim_end_matches('/');
        let url = format!("{base}/.well-known/openapi.json");
        // The advertised URI can carry a token in its path or query.
        let shown = redact_endpoint(base);
        tokio::time::timeout(SPEC_FETCH_TIMEOUT, async {
            let resp = self.client.get(&url).send().await?;
            let status = resp.status();
            if !status.is_success() {
                anyhow::bail!("fetching from {shown}: upstream returned HTTP {status}");
            }
            Ok(resp.bytes().await?)
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!("fetching from {shown}: timed out after {SPEC_FETCH_TIMEOUT:?}")
        })?
    }
}

/// Bound the full fetch, including response-body reads, not just response headers.
const SPEC_FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound the fetch phase so route reconciliation still runs after partial failure.
const SPEC_FETCH_BATCH_TIMEOUT: Duration = Duration::from_secs(15);
/// Fetch distinct `OpenAPI` documents concurrently without overwhelming instances.
const MAX_CONCURRENT_SPEC_FETCHES: usize = 16;
/// Try a small number of replicas for the same hash concurrently.
const MAX_CONCURRENT_SPEC_FETCH_CANDIDATES: usize = 2;

/// Lower bound on the directory poll cadence (`tokio::time::interval` panics on
/// a zero period; also avoids a hot loop on a misconfigured interval).
const MIN_SYNC_INTERVAL: Duration = Duration::from_secs(1);

/// Upper bound on a single reconcile pass. A hung `list_all_instances` call or
/// a slow spec fetch is abandoned after this so it can neither block subsequent
/// ticks nor stall shutdown.
const SYNC_TIMEOUT: Duration = Duration::from_secs(30);

/// Spawn the background directory-sync loop. Returns immediately; the task runs
/// until `cancel` fires.
///
/// Driven entirely through the [`GatewayProvider`] trait, so the loop is
/// agnostic to the concrete edge (the built-in reverse proxy, or an external
/// Kong/Tyk adapter): pass whichever provider the deployment profile selected.
pub fn spawn_directory_sync(
    provider: Arc<dyn GatewayProvider>,
    directory: Arc<dyn DirectoryClient>,
    fetcher: Arc<dyn SpecFetcher>,
    interval: Duration,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(directory_sync_loop(
        provider, directory, fetcher, interval, cancel,
    ))
}

/// Poll the directory on a fixed cadence, reconciling the proxy route table,
/// until `cancel` fires.
async fn directory_sync_loop(
    provider: Arc<dyn GatewayProvider>,
    directory: Arc<dyn DirectoryClient>,
    fetcher: Arc<dyn SpecFetcher>,
    interval: Duration,
    cancel: CancellationToken,
) {
    let mut ticker = tokio::time::interval(interval.max(MIN_SYNC_INTERVAL));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Persisted across ticks so an unchanged snapshot can be skipped.
    let mut state = SyncState::default();

    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            _ = ticker.tick() => {
                if reconcile_pass(
                    provider.as_ref(),
                    directory.as_ref(),
                    fetcher.as_ref(),
                    &mut state,
                    &cancel,
                )
                    .await
                    .is_break()
                {
                    break;
                }
            }
        }
    }
    tracing::info!("gateway directory-sync stopping");
}

/// Run a single reconcile pass, bounded by `SYNC_TIMEOUT` and cancel-aware.
///
/// A hung `list_all_instances` call or a slow spec fetch is abandoned after the
/// timeout so it can neither block the next tick nor stall shutdown; a fired
/// `cancel` short-circuits the pass immediately. Returns
/// [`ControlFlow::Break`] when the loop should stop.
async fn reconcile_pass(
    provider: &dyn GatewayProvider,
    directory: &dyn DirectoryClient,
    fetcher: &dyn SpecFetcher,
    state: &mut SyncState,
    cancel: &CancellationToken,
) -> std::ops::ControlFlow<()> {
    tokio::select! {
        () = cancel.cancelled() => std::ops::ControlFlow::Break(()),
        result = tokio::time::timeout(SYNC_TIMEOUT, reconcile(provider, directory, fetcher, state)) => {
            if result.is_err() {
                tracing::warn!(
                    timeout_secs = SYNC_TIMEOUT.as_secs(),
                    "gateway directory-sync reconcile timed out; abandoning pass",
                );
            }
            std::ops::ControlFlow::Continue(())
        }
    }
}

/// Run one reconcile pass, logging (but swallowing) a directory poll failure so
/// the loop keeps retrying on its cadence.
async fn reconcile(
    provider: &dyn GatewayProvider,
    directory: &dyn DirectoryClient,
    fetcher: &dyn SpecFetcher,
    state: &mut SyncState,
) {
    if let Err(err) = sync_once_stateful(provider, directory, fetcher, state).await {
        tracing::warn!(error = %err, "gateway directory-sync poll failed");
    }
}

/// Poll the directory once and reconcile it into the route table, using `state`
/// to skip the fetch + rebuild when the snapshot is unchanged. Errors only if
/// the directory poll itself fails; per-gear problems are logged and skipped.
async fn sync_once_stateful(
    provider: &dyn GatewayProvider,
    directory: &dyn DirectoryClient,
    fetcher: &dyn SpecFetcher,
    state: &mut SyncState,
) -> anyhow::Result<()> {
    let instances = directory.list_all_instances().await?;
    reconcile_snapshot(provider, fetcher, instances, state).await;
    Ok(())
}

/// One-shot reconcile with a throwaway [`SyncState`], so it always performs a
/// full pass. Test-only convenience over [`sync_once_stateful`].
#[cfg(test)]
async fn sync_once(
    provider: &dyn GatewayProvider,
    directory: &dyn DirectoryClient,
    fetcher: &dyn SpecFetcher,
) -> anyhow::Result<()> {
    sync_once_stateful(provider, directory, fetcher, &mut SyncState::default()).await
}

/// Whether the edge can route to an instance: it advertises a REST endpoint and
/// a published spec. gRPC-only instances are not routable here — the edge
/// proxies HTTP — so they neither become routes nor decide serving/fallback.
fn is_proxyable(instance: &ServiceInstanceInfo) -> bool {
    instance.rest_endpoint.is_some() && instance.openapi_spec_hash.is_some()
}

/// Lets each poll skip the spec re-fetch and router rebuild when the snapshot
/// is unchanged — a k8s `resourceVersion` / xDS `version_info` analogue.
#[derive(Default)]
struct SyncState {
    /// Fingerprint of the last complete route-template reconciliation.
    last_applied: Option<u64>,
    /// `OpenAPI` documents cached by their lowercase-hex SHA-256, so a hash the
    /// edge has already fetched and verified is never fetched again. Pruned each
    /// pass to the set of hashes still advertised, so documents no instance
    /// advertises anymore are dropped.
    spec_cache: HashMap<String, Bytes>,
}

/// Prefer serving instances per gear for edge routing.
///
/// If a gear has any serving (`Ready`/`Healthy`) instance, keep only its
/// serving instances; otherwise keep its not-yet-serving instances, so a gear
/// still coming up is not dropped from the edge (the same fallback as directory
/// name round-robin). A `Draining` instance is never kept — draining means
/// "stop routing new work," so a gear whose only instances are draining leaves
/// the edge entirely rather than serving new requests a `503` drain response.
/// Instances past their lease grace window are already absent from the snapshot.
///
/// "Serving" is decided only among [`is_proxyable`] instances: the edge routes
/// HTTP, so a serving gRPC-only replica carries no route that could stand in for
/// a starting REST replica of the same gear. Counting it would drop that REST
/// replica and leave the gear with no usable HTTP endpoint.
fn prefer_serving_per_gear(instances: Vec<ServiceInstanceInfo>) -> Vec<ServiceInstanceInfo> {
    let gears_with_serving: HashSet<String> = instances
        .iter()
        .filter(|i| is_proxyable(i) && i.state.is_serving())
        .map(|i| i.gear.clone())
        .collect();
    instances
        .into_iter()
        // A draining instance is shutting down: never route new work to it, even
        // as a fallback, so a draining-only gear is dropped from the route table.
        .filter(|i| i.state != InstanceState::Draining)
        .filter(|i| i.state.is_serving() || !gears_with_serving.contains(&i.gear))
        .collect()
}

/// Order-independent fingerprint over the proxyable instances (those with a
/// REST endpoint and a spec hash): gear, instance id, authority, and spec hash
/// — every input the route table depends on.
fn snapshot_fingerprint(instances: &[ServiceInstanceInfo]) -> u64 {
    let mut entries: Vec<(&str, &str, &str, &str)> = instances
        .iter()
        .filter_map(|i| {
            let rest = i.rest_endpoint.as_ref()?;
            let hash = i.openapi_spec_hash.as_deref()?;
            Some((
                i.gear.as_str(),
                i.instance_id.as_str(),
                rest.uri.as_str(),
                hash,
            ))
        })
        .collect();
    entries.sort_unstable();
    let mut hasher = DefaultHasher::new();
    entries.hash(&mut hasher);
    hasher.finish()
}

/// Reconcile a whole directory snapshot into the route table in one batched
/// apply (one router rebuild per poll), skipping the pass entirely when the
/// snapshot is unchanged since the last full apply.
async fn reconcile_snapshot(
    provider: &dyn GatewayProvider,
    fetcher: &dyn SpecFetcher,
    instances: Vec<ServiceInstanceInfo>,
    state: &mut SyncState,
) {
    let instances = prefer_serving_per_gear(instances);
    // Refresh request-time cutoffs even when endpoint metadata did not change.
    // Update before any spec fetch so a slow fetch cannot leave an omitted or
    // superseded endpoint serving requests.
    provider.update_directory_routes(
        instances
            .iter()
            .filter_map(|instance| {
                let rest = instance.rest_endpoint.as_ref()?;
                instance.openapi_spec_hash.as_ref()?;
                let endpoint = Endpoint::parse(&rest.uri).ok()?;
                Some(DirectoryRoute {
                    instance: GearInstance::new(
                        GearName::from(instance.gear.as_str()),
                        &instance.instance_id,
                    ),
                    endpoint,
                    valid_until: rest.route_valid_until,
                })
            })
            .collect(),
    );

    // Fast path: if the proxyable snapshot is byte-for-byte the same as the one
    // we last applied in full, there is nothing to fetch or rebuild.
    let fingerprint = snapshot_fingerprint(&instances);
    if state.last_applied == Some(fingerprint) {
        tracing::debug!(
            fingerprint,
            "directory snapshot unchanged since last apply; skipping spec fetch and route rebuild",
        );
        return;
    }

    let Resolved {
        desired,
        to_register,
        complete,
    } = resolve_snapshot(fetcher, instances, &mut state.spec_cache).await;

    let removals = provider
        .registered_instances()
        .into_iter()
        .filter(|instance| !desired.contains(instance))
        .collect::<Vec<_>>();
    provider.apply_snapshot(to_register, &removals).await;

    // Partial results should retry on the next poll.
    state.last_applied = complete.then_some(fingerprint);
}

/// Outcome of resolving a directory snapshot into registrable routes.
struct Resolved {
    /// Every (gear, `instance_id`) in the snapshot — the prune baseline, so a
    /// still-present instance whose spec fetch merely failed is not dropped.
    desired: HashSet<GearInstance>,
    /// Instances whose routes were successfully extracted.
    to_register: Vec<InstanceSpec<'static>>,
    /// Whether every proxyable instance resolved; when `false` the fingerprint
    /// is not cached, so the next poll retries.
    complete: bool,
}

/// Resolve every instance in a snapshot into routes, fetching each distinct
/// `OpenAPI` document from its instances and caching it by hash in `cache`
/// across passes (`Bytes` is ref-counted, so instances that share a hash share
/// one copy). The fetch phase is bounded and may return partial results, so
/// slow instances cannot prevent route additions or removals from being
/// applied. `cache` is pruned to the hashes still advertised.
async fn resolve_snapshot(
    fetcher: &dyn SpecFetcher,
    instances: Vec<ServiceInstanceInfo>,
    cache: &mut HashMap<String, Bytes>,
) -> Resolved {
    let mut desired: HashSet<GearInstance> = HashSet::new();
    let mut to_register: Vec<InstanceSpec<'static>> = Vec::with_capacity(instances.len());
    let mut complete = true;
    // Keep only documents still advertised and fetch each uncached hash once.
    let mut advertised: HashSet<String> = HashSet::new();
    let mut pending: HashMap<String, Vec<String>> = HashMap::new();

    for inst in &instances {
        let Some(hash) = &inst.openapi_spec_hash else {
            continue;
        };
        advertised.insert(hash.clone());
        if !cache.contains_key(hash)
            && let Some(rest) = &inst.rest_endpoint
        {
            let candidates = pending.entry(hash.clone()).or_default();
            if !candidates.contains(&rest.uri) {
                candidates.push(rest.uri.clone());
            }
        }
    }

    cache.retain(|hash, _| advertised.contains(hash));

    let mut pending_hashes = pending.len();
    let resolved_documents = futures_util::stream::iter(pending)
        .map(|(hash, rest_uris)| async move {
            let mut candidates = futures_util::stream::iter(rest_uris)
                .map(|rest_uri| async move {
                    let result =
                        tokio::time::timeout(SPEC_FETCH_TIMEOUT, fetcher.fetch(&rest_uri)).await;
                    (rest_uri, result)
                })
                .buffer_unordered(MAX_CONCURRENT_SPEC_FETCH_CANDIDATES);
            while let Some((rest_uri, result)) = candidates.next().await {
                match result {
                    Ok(Ok(doc)) => {
                        let actual = toolkit::directory::openapi_spec_hash(&doc);
                        if actual == hash {
                            return (hash, Some(doc));
                        }
                        tracing::warn!(
                            rest = %redact_endpoint(&rest_uri),
                            advertised = %hash,
                            actual = %actual,
                            "fetched OpenAPI document hash mismatch; trying another instance",
                        );
                    }
                    Ok(Err(err)) => tracing::warn!(
                        rest = %redact_endpoint(&rest_uri),
                        error = %err,
                        "could not fetch OpenAPI document from instance",
                    ),
                    Err(_) => tracing::warn!(
                        rest = %redact_endpoint(&rest_uri),
                        timeout_secs = SPEC_FETCH_TIMEOUT.as_secs(),
                        "timed out fetching OpenAPI document from instance",
                    ),
                }
            }
            (hash, None)
        })
        .buffer_unordered(MAX_CONCURRENT_SPEC_FETCHES);
    tokio::pin!(resolved_documents);
    let deadline = tokio::time::Instant::now() + SPEC_FETCH_BATCH_TIMEOUT;
    loop {
        match tokio::time::timeout_at(deadline, resolved_documents.next()).await {
            Ok(Some((hash, Some(doc)))) => {
                cache.insert(hash, doc);
                pending_hashes -= 1;
            }
            Ok(Some((_, None))) => pending_hashes -= 1,
            Ok(None) => break,
            Err(_) => {
                tracing::warn!(
                    pending_hashes,
                    timeout_secs = SPEC_FETCH_BATCH_TIMEOUT.as_secs(),
                    "OpenAPI fetch phase timed out; applying routes resolved so far",
                );
                break;
            }
        }
    }

    for inst in instances {
        let gear = GearName::from(inst.gear.as_str());
        let proxyable = is_proxyable(&inst);
        if proxyable {
            desired.insert(GearInstance::new(gear.clone(), &inst.instance_id));
        }
        match resolve_instance_spec(&inst, &gear, cache) {
            Some(spec) => to_register.push(spec),
            None if proxyable => complete = false,
            None => {}
        }
    }

    Resolved {
        desired,
        to_register,
        complete,
    }
}

/// Resolve one instance into an [`InstanceSpec`] ready for registration, or
/// `None` if it is not proxyable (no REST endpoint, unparseable URI, or no
/// advertised `OpenAPI` hash) or its document could not be fetched/verified.
/// Skips are logged by the helpers so one bad gear cannot stall discovery of
/// the rest.
///
/// Multiple instances of the same gear can be registered side-by-side; the
/// instance-keyed [`ProxyRegistry`] retains every instance. Profile 3 selects a
/// single, stable endpoint per gear and delegates cross-replica load balancing
/// to the k8s Service DNS; retaining all instances is the seam for Profile 2
/// multi-worker selection.
///
/// The discovery snapshot ([`DirectoryClient::list_all_instances`]) is
/// deliberately spec-less: the full `OpenAPI` document is fetched from the
/// instance and cached by hash, so a hash the edge has already verified is
/// reused across instances and across passes.
fn resolve_instance_spec(
    inst: &ServiceInstanceInfo,
    gear: &GearName,
    cache: &HashMap<String, Bytes>,
) -> Option<InstanceSpec<'static>> {
    let rest = inst.rest_endpoint.as_ref()?;
    let endpoint = parse_endpoint(gear.as_str(), &rest.uri)?;
    let hash = inst.openapi_spec_hash.as_deref()?;
    let spec = cache.get(hash)?.clone();

    Some(InstanceSpec {
        gear: gear.clone(),
        instance_id: inst.instance_id.clone(),
        spec: OpenApiSpec::SerializedJson(spec),
        endpoint,
    })
}

/// Parse a gear's advertised REST endpoint, logging and returning `None` on a
/// malformed URI so the caller can skip the gear.
fn parse_endpoint(gear: &str, uri: &str) -> Option<Endpoint> {
    match Endpoint::parse(uri) {
        Ok(endpoint) => Some(endpoint),
        Err(err) => {
            // The text of the error repeats the whole URI, so only its reason is logged.
            let reason = match &err {
                GatewayError::InvalidEndpoint { reason, .. } => reason.as_str(),
                _ => "invalid endpoint",
            };
            tracing::warn!(
                gear = %gear,
                uri = %redact_endpoint(uri),
                error = %reason,
                "skipping gear with unparseable REST endpoint",
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        HttpSpecFetcher, MAX_CONCURRENT_SPEC_FETCHES, SPEC_FETCH_BATCH_TIMEOUT, SPEC_FETCH_TIMEOUT,
        SpecFetcher, SyncState, prefer_serving_per_gear, resolve_snapshot, snapshot_fingerprint,
        spawn_directory_sync, sync_once, sync_once_stateful,
    };
    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::get;
    use bytes::Bytes;
    use cf_system_sdks::directory::InstanceState;
    use futures_util::StreamExt;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use toolkit_gateway::{
        Endpoint, GatewayError, GatewayProvider, GearInstance, GearName, InstanceSpec, OpenApiSpec,
        ProxyRegistry, ToolKitGatewayProvider,
    };

    use cf_system_sdks::directory::{
        DirectoryClient, RegisterInstanceInfo, ReportedState, ServiceEndpoint, ServiceInstanceInfo,
    };
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;
    use toolkit::directory::test_support::ManagerDirectoryClient;
    use toolkit::runtime::GearManager;

    /// A REST-proxyable instance (a REST endpoint and a published spec hash),
    /// as the directory reports for a REST gear — the only kind the edge routes,
    /// and so the only kind that decides serving vs fallback.
    fn instance(gear: &str, id: &str, state: InstanceState) -> ServiceInstanceInfo {
        ServiceInstanceInfo::new(gear, id)
            .with_state(state)
            .with_rest_endpoint(Some(ServiceEndpoint::new(format!(
                "http://{gear}-{id}:8080"
            ))))
            .with_openapi_spec_hash(Some(format!("hash-{gear}")))
    }

    /// A gRPC-only instance (no REST endpoint, no spec hash): the edge cannot
    /// route it, so it must not influence REST serving/fallback selection.
    fn grpc_only_instance(gear: &str, id: &str, state: InstanceState) -> ServiceInstanceInfo {
        ServiceInstanceInfo::new(gear, id).with_state(state)
    }

    #[test]
    fn prefer_serving_keeps_only_serving_when_any_serves() {
        let picked = prefer_serving_per_gear(vec![
            instance("billing", "a", InstanceState::Healthy),
            instance("billing", "b", InstanceState::Draining),
            instance("billing", "c", InstanceState::Quarantined),
        ]);
        let ids: Vec<_> = picked.iter().map(|i| i.instance_id.as_str()).collect();
        assert_eq!(ids, ["a"], "only the serving instance is routed to");
    }

    #[test]
    fn prefer_serving_falls_back_to_all_when_none_serve() {
        let mut picked = prefer_serving_per_gear(vec![
            instance("billing", "a", InstanceState::Registered),
            instance("billing", "b", InstanceState::Quarantined),
        ]);
        picked.sort_by(|x, y| x.instance_id.cmp(&y.instance_id));
        let ids: Vec<_> = picked.iter().map(|i| i.instance_id.as_str()).collect();
        assert_eq!(
            ids,
            ["a", "b"],
            "with no serving instance, every visible instance is kept"
        );
    }

    #[test]
    fn prefer_serving_is_per_gear() {
        // One gear serving, another with none serving: each decided on its own.
        let picked = prefer_serving_per_gear(vec![
            instance("billing", "a", InstanceState::Healthy),
            instance("billing", "b", InstanceState::Registered),
            instance("catalog", "c", InstanceState::Registered),
        ]);
        let mut kept: Vec<_> = picked.iter().map(|i| i.instance_id.as_str()).collect();
        kept.sort_unstable();
        assert_eq!(
            kept,
            ["a", "c"],
            "serving-only for billing, fallback for catalog"
        );
    }

    #[test]
    fn prefer_serving_ignores_a_grpc_only_serving_replica() {
        // A serving gRPC-only replica carries no HTTP route, so it must not mark
        // its gear as "serving" and suppress a starting REST replica — otherwise
        // the gear would lose its only usable REST endpoint from the edge.
        let picked = prefer_serving_per_gear(vec![
            grpc_only_instance("billing", "grpc", InstanceState::Healthy),
            instance("billing", "rest", InstanceState::Registered),
        ]);
        let ids: Vec<_> = picked.iter().map(|i| i.instance_id.as_str()).collect();
        assert!(
            ids.contains(&"rest"),
            "a starting REST replica must survive a serving gRPC-only replica, got {ids:?}"
        );
    }

    #[test]
    fn prefer_serving_drops_draining_even_as_fallback() {
        // A gear whose only instance is draining leaves the edge entirely: a
        // draining instance must never be a routing target, not even a fallback
        // (otherwise a gracefully-stopping gear keeps its route and answers new
        // requests a 503 drain response instead of the route being withdrawn).
        let picked =
            prefer_serving_per_gear(vec![instance("billing", "a", InstanceState::Draining)]);
        assert!(
            picked.is_empty(),
            "a draining-only gear must be dropped from the edge, got {picked:?}"
        );

        // Draining is dropped while a co-located not-yet-serving instance stays.
        let picked = prefer_serving_per_gear(vec![
            instance("billing", "a", InstanceState::Draining),
            instance("billing", "b", InstanceState::Registered),
        ]);
        let ids: Vec<_> = picked.iter().map(|i| i.instance_id.as_str()).collect();
        assert_eq!(ids, ["b"], "draining dropped, starting kept");
    }

    /// Wraps a [`ToolKitGatewayProvider`] and counts how many times
    /// [`GatewayProvider::apply_snapshot`] actually runs, so tests can assert
    /// the sync loop skips the rebuild when the snapshot is unchanged.
    struct CountingProvider {
        inner: ToolKitGatewayProvider,
        applies: Arc<AtomicUsize>,
    }

    impl CountingProvider {
        fn new(registry: Arc<ProxyRegistry>) -> (Self, Arc<AtomicUsize>) {
            let applies = Arc::new(AtomicUsize::new(0));
            let provider = Self {
                inner: ToolKitGatewayProvider::new(registry),
                applies: Arc::clone(&applies),
            };
            (provider, applies)
        }
    }

    #[async_trait::async_trait]
    impl GatewayProvider for CountingProvider {
        async fn register_routes(
            &self,
            gear: &GearName,
            instance_id: &str,
            spec: OpenApiSpec<'_>,
            endpoint: &Endpoint,
        ) -> Result<(), GatewayError> {
            self.inner
                .register_routes(gear, instance_id, spec, endpoint)
                .await
        }

        async fn deregister_routes(
            &self,
            gear: &GearName,
            instance_id: &str,
        ) -> Result<(), GatewayError> {
            self.inner.deregister_routes(gear, instance_id).await
        }

        fn registered_instances(&self) -> Vec<GearInstance> {
            self.inner.registered_instances()
        }

        async fn apply_snapshot<'a>(
            &self,
            instances: Vec<InstanceSpec<'a>>,
            removals: &[GearInstance],
        ) {
            self.applies.fetch_add(1, Ordering::SeqCst);
            self.inner.apply_snapshot(instances, removals).await;
        }
    }

    fn public_spec(gear: &str, path: &str) -> String {
        serde_json::json!({
            "openapi": "3.1.0",
            "info": { "title": gear, "version": "1.0.0" },
            "paths": { path: { "get": { "x-toolkit-visibility": "exposed", "responses": {} } } },
        })
        .to_string()
    }

    /// Register an instance advertising only a spec hash (as a worker does),
    /// serving the matching document from `fetcher` so the edge's fetch verifies.
    async fn register(
        dir: &dyn DirectoryClient,
        fetcher: &MapFetcher,
        gear: &str,
        uri: &str,
        spec: String,
    ) -> (String, toolkit::directory::RegistrationLease) {
        let hash = toolkit::directory::openapi_spec_hash(spec.as_bytes());
        fetcher.set(uri, &spec);
        let instance_id = uuid::Uuid::new_v4().to_string();
        let acknowledgment = dir
            .register_with_lease(
                RegisterInstanceInfo::new(gear, instance_id.clone())
                    .with_rest_endpoint(ServiceEndpoint::new(uri))
                    .with_openapi_spec_hash(hash),
            )
            .await
            .unwrap();
        (instance_id, acknowledgment.lease)
    }

    /// A [`SpecFetcher`] over an explicit `rest-uri -> document` map: tests set
    /// the document each instance serves, so the edge's fetch verifies against
    /// the advertised hash. It also counts fetches (to assert a hash is fetched
    /// at most once) and can serve a document whose hash deliberately differs
    /// from the advertised one (the hash-mismatch path).
    #[derive(Default)]
    struct MapFetcher {
        docs: parking_lot::Mutex<HashMap<String, Bytes>>,
        fetches: AtomicUsize,
    }

    impl MapFetcher {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn set(&self, rest_endpoint_uri: &str, doc: &str) {
            self.docs
                .lock()
                .insert(rest_endpoint_uri.to_owned(), Bytes::from(doc.to_owned()));
        }

        fn fetch_count(&self) -> usize {
            self.fetches.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl SpecFetcher for MapFetcher {
        async fn fetch(&self, rest_endpoint_uri: &str) -> anyhow::Result<Bytes> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            self.docs
                .lock()
                .get(rest_endpoint_uri)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("no document served at {rest_endpoint_uri}"))
        }
    }

    #[derive(Default)]
    struct BlockingFetcher {
        fetches: AtomicUsize,
        all_started: Notify,
    }

    #[async_trait::async_trait]
    impl SpecFetcher for BlockingFetcher {
        async fn fetch(&self, _rest_endpoint_uri: &str) -> anyhow::Result<Bytes> {
            if self.fetches.fetch_add(1, Ordering::SeqCst) + 1 == MAX_CONCURRENT_SPEC_FETCHES {
                self.all_started.notify_one();
            }
            std::future::pending().await
        }
    }

    async fn start_http_server(router: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        (format!("http://{address}"), server)
    }

    async fn openapi_document() -> &'static str {
        r#"{"openapi":"3.1.0"}"#
    }

    async fn unavailable() -> StatusCode {
        StatusCode::SERVICE_UNAVAILABLE
    }

    async fn slow_body() -> axum::response::Response {
        let body = axum::body::Body::from_stream(
            futures_util::stream::once(async {
                Ok::<_, std::convert::Infallible>(Bytes::from_static(b"{"))
            })
            .chain(futures_util::stream::pending::<
                Result<Bytes, std::convert::Infallible>,
            >()),
        );
        axum::response::IntoResponse::into_response(body)
    }

    #[tokio::test]
    async fn http_spec_fetcher_handles_base_uri_and_rejects_error_status() {
        let router = Router::new().route("/.well-known/openapi.json", get(openapi_document));
        let (base_uri, server) = start_http_server(router).await;
        let fetcher = HttpSpecFetcher::new(None).unwrap();
        let expected = Bytes::from(r#"{"openapi":"3.1.0"}"#);

        assert_eq!(fetcher.fetch(&base_uri).await.unwrap(), expected);
        assert_eq!(
            fetcher.fetch(&format!("{base_uri}/")).await.unwrap(),
            expected
        );
        server.abort();

        let router = Router::new().route("/.well-known/openapi.json", get(unavailable));
        let (base_uri, server) = start_http_server(router).await;
        assert!(fetcher.fetch(&base_uri).await.is_err());
        server.abort();
    }

    /// An advertised URI can carry a token in its path or query (the directory
    /// accepts both): no failure of a fetch, and no log event about it, shows it.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn a_failed_spec_fetch_does_not_show_the_path_or_query() {
        let router = Router::new()
            .route("/ok-s3cret/.well-known/openapi.json", get(openapi_document))
            .fallback(unavailable);
        let (base_uri, server) = start_http_server(router).await;
        let fetcher = HttpSpecFetcher::new(None).unwrap();

        let uri = format!("{base_uri}/down-s3cret?token=s3cret");
        let err = format!("{:#}", fetcher.fetch(&uri).await.unwrap_err());
        assert!(err.contains(&base_uri) && err.contains("503"), "{err}");
        assert!(!err.contains("s3cret"), "{err}");

        // One instance answers with an error, the other with a document that
        // does not match the advertised hash.
        for path in ["down-s3cret?token=s3cret", "ok-s3cret"] {
            let uri = format!("{base_uri}/{path}");
            let instance = instance_with_hash("calc", &uri, Some("advertised"));
            let resolved = resolve_snapshot(&fetcher, vec![instance], &mut HashMap::new()).await;
            assert!(!resolved.complete, "{path}");
        }
        assert!(logs_contain("could not fetch OpenAPI document"));
        assert!(logs_contain("OpenAPI document hash mismatch"));
        assert!(logs_contain(&format!("rest={base_uri}")));
        assert!(!logs_contain("s3cret"));
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    #[tracing_test::traced_test]
    async fn a_spec_fetch_that_times_out_does_not_show_the_path_or_query() {
        let instance = instance_with_hash("calc", "http://calc:1/s3cret?s3cret", Some("h"));
        let fetcher = BlockingFetcher::default();
        let resolved = resolve_snapshot(&fetcher, vec![instance], &mut HashMap::new()).await;
        assert!(!resolved.complete);
        assert!(logs_contain("timed out fetching OpenAPI document"));
        assert!(logs_contain("rest=http://calc:1 "));
        assert!(!logs_contain("s3cret"));
    }

    #[test]
    #[tracing_test::traced_test]
    fn an_unparseable_rest_endpoint_is_logged_without_its_value() {
        for (uri, shown) in [
            ("ftp://user:s3cret@calc:21/s3cret", "uri=ftp://calc:21 "),
            ("http://user:s3cret@ca lc/", "uri=<unparsable endpoint> "),
        ] {
            assert!(super::parse_endpoint("calc", uri).is_none(), "{uri}");
            assert!(logs_contain(shown), "{shown}");
        }
        assert!(logs_contain("unsupported scheme 'ftp'"));
        assert!(!logs_contain("s3cret"));
    }

    /// Under `tls.between_processes: native` the fetcher reaches an instance
    /// in plaintext only at a loopback IP literal; `localhost` by name is
    /// refused before anything is sent (ADR-0013 "Exemptions").
    #[tokio::test]
    async fn http_spec_fetcher_follows_the_native_transport_rules() {
        let router = Router::new().route("/.well-known/openapi.json", get(openapi_document));
        let (base_uri, server) = start_http_server(router).await;
        let native = toolkit_contract::runtime::tls::ClientTlsContext::new(
            toolkit_security::tls::BetweenProcesses::Native,
            std::collections::BTreeMap::new(),
            None,
        )
        .unwrap();
        let fetcher = HttpSpecFetcher::new(Some(&native)).unwrap();
        assert!(base_uri.starts_with("http://127.0.0.1:"), "{base_uri}");
        assert!(fetcher.fetch(&base_uri).await.is_ok());
        let by_name = base_uri.replace("127.0.0.1", "localhost");
        let err = format!("{:#}", fetcher.fetch(&by_name).await.unwrap_err());
        assert!(err.contains("loopback IP literal"), "{err}");
        server.abort();
    }

    #[tokio::test]
    async fn http_spec_fetcher_times_out_while_reading_response_body() {
        let router = Router::new().route("/.well-known/openapi.json", get(slow_body));
        let (base_uri, server) = start_http_server(router).await;
        let fetcher = HttpSpecFetcher::new(None).unwrap();

        let result = tokio::time::timeout(
            SPEC_FETCH_TIMEOUT + Duration::from_secs(2),
            fetcher.fetch(&base_uri),
        )
        .await
        .expect("fetch should enforce its timeout before the outer deadline");
        assert!(
            result.is_err(),
            "an incomplete body must not hang the fetch"
        );
        server.abort();
    }

    #[tokio::test]
    async fn fetches_are_concurrent_and_failed_instances_do_not_block_route_updates() {
        let mgr = Arc::new(GearManager::new());
        let dir: Arc<dyn DirectoryClient> = Arc::new(ManagerDirectoryClient::new(Arc::clone(&mgr)));
        let initial_fetcher = MapFetcher::new();
        register(
            dir.as_ref(),
            &initial_fetcher,
            "calc",
            "http://calc:8080",
            public_spec("calc", "/calc/v1/add"),
        )
        .await;
        let (billing, billing_lease) = register(
            dir.as_ref(),
            &initial_fetcher,
            "billing",
            "http://billing:9090",
            public_spec("billing", "/billing/v1/pay"),
        )
        .await;

        let registry = Arc::new(ProxyRegistry::new());
        let provider = ToolKitGatewayProvider::new(Arc::clone(&registry));
        let mut state = SyncState::default();
        sync_once_stateful(
            &provider,
            dir.as_ref(),
            initial_fetcher.as_ref(),
            &mut state,
        )
        .await
        .unwrap();
        assert!(registry.match_path("/calc/v1/add").is_some());
        assert!(registry.match_path("/billing/v1/pay").is_some());

        dir.deregister_instance("billing", &billing, billing_lease)
            .await
            .unwrap();
        for index in 0..=MAX_CONCURRENT_SPEC_FETCHES {
            let gear = format!("slow-{index}");
            let spec = public_spec(&gear, &format!("/{gear}/v1/route"));
            dir.register_instance(
                RegisterInstanceInfo::new(&gear, uuid::Uuid::new_v4().to_string())
                    .with_rest_endpoint(ServiceEndpoint::new(format!("http://{gear}:8080")))
                    .with_openapi_spec_hash(toolkit::directory::openapi_spec_hash(spec.as_bytes())),
            )
            .await
            .unwrap();
        }
        assert_eq!(
            dir.list_all_instances().await.unwrap().len(),
            MAX_CONCURRENT_SPEC_FETCHES + 2
        );

        let fetcher = BlockingFetcher::default();
        let sync = sync_once_stateful(&provider, dir.as_ref(), &fetcher, &mut state);
        tokio::pin!(sync);
        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(1), fetcher.all_started.notified()) => {
                assert!(result.is_ok(), "timed out waiting for concurrent fetches to start");
            }
            result = &mut sync => panic!("sync completed before all fetches started: {result:?}"),
        }
        assert_eq!(
            fetcher.fetches.load(Ordering::SeqCst),
            MAX_CONCURRENT_SPEC_FETCHES,
            "the configured number of distinct documents starts concurrently"
        );

        tokio::time::timeout(SPEC_FETCH_BATCH_TIMEOUT + Duration::from_secs(1), &mut sync)
            .await
            .expect("fetch phase timeout allows route reconciliation to finish")
            .unwrap();
        assert!(registry.match_path("/calc/v1/add").is_some());
        assert!(registry.match_path("/billing/v1/pay").is_none());
    }

    #[tokio::test]
    async fn hash_mismatch_falls_back_to_another_instance_uri() {
        let fetcher = MapFetcher::new();
        let spec = public_spec("calc", "/calc/v1/sub");
        let stale_spec = public_spec("calc", "/calc/v1/add");
        let hash = toolkit::directory::openapi_spec_hash(spec.as_bytes());
        fetcher.set("http://calc-a:8080", &stale_spec);
        fetcher.set("http://calc-b:8080", &spec);

        let instances = vec![
            instance_with_hash("calc", "http://calc-a:8080", Some(&hash)),
            instance_with_hash("calc", "http://calc-b:8080", Some(&hash)),
        ];
        let resolved = resolve_snapshot(fetcher.as_ref(), instances, &mut HashMap::new()).await;

        assert!(resolved.complete, "the healthy replica satisfies the hash");
        assert_eq!(resolved.to_register.len(), 2);
        assert_eq!(
            fetcher.fetch_count(),
            2,
            "the second URI is tried after the first returns a hash mismatch"
        );
    }

    #[tokio::test]
    async fn sync_registers_public_routes_then_prunes_removed_gears() {
        let mgr = Arc::new(GearManager::new());
        let dir: Arc<dyn DirectoryClient> = Arc::new(ManagerDirectoryClient::new(Arc::clone(&mgr)));
        let fetcher = MapFetcher::new();

        let (calc_instance, calc_instance_lease) = register(
            dir.as_ref(),
            &fetcher,
            "calc",
            "http://calc:8080",
            public_spec("calc", "/calc/v1/add"),
        )
        .await;
        register(
            dir.as_ref(),
            &fetcher,
            "billing",
            "http://billing:9090",
            public_spec("billing", "/billing/v1/pay"),
        )
        .await;

        let registry = Arc::new(ProxyRegistry::new());
        let provider = ToolKitGatewayProvider::new(Arc::clone(&registry));

        sync_once(&provider, dir.as_ref(), fetcher.as_ref())
            .await
            .unwrap();

        assert!(registry.match_path("/calc/v1/add").is_some());
        assert!(registry.match_path("/billing/v1/pay").is_some());
        assert_eq!(registry.instance_count(), 2);

        // Remove the calc instance; its gear disappears from the directory and
        // the next sync prunes it, leaving billing intact.
        dir.deregister_instance("calc", &calc_instance, calc_instance_lease)
            .await
            .unwrap();
        sync_once(&provider, dir.as_ref(), fetcher.as_ref())
            .await
            .unwrap();

        assert!(registry.match_path("/calc/v1/add").is_none());
        assert!(registry.match_path("/billing/v1/pay").is_some());
        assert!(!registry.contains_gear(&GearName::from("calc")));
    }

    #[tokio::test]
    async fn sync_picks_up_spec_change_on_resync() {
        let mgr = Arc::new(GearManager::new());
        let dir: Arc<dyn DirectoryClient> = Arc::new(ManagerDirectoryClient::new(Arc::clone(&mgr)));
        let fetcher = MapFetcher::new();

        // Initial spec exposes /calc/v1/add.
        let (id, lease) = register(
            dir.as_ref(),
            &fetcher,
            "calc",
            "http://calc:8080",
            public_spec("calc", "/calc/v1/add"),
        )
        .await;

        let registry = Arc::new(ProxyRegistry::new());
        let provider = ToolKitGatewayProvider::new(Arc::clone(&registry));
        sync_once(&provider, dir.as_ref(), fetcher.as_ref())
            .await
            .unwrap();
        assert!(registry.match_path("/calc/v1/add").is_some());
        assert!(registry.match_path("/calc/v1/sub").is_none());

        // The same instance re-publishes a changed document: /add removed,
        // /sub added. Because each poll re-fetches and fully rebuilds, the next
        // sync reflects the new document exactly (not a stale union of both).
        let new_spec = public_spec("calc", "/calc/v1/sub");
        fetcher.set("http://calc:8080", &new_spec);
        dir.register_instance(
            RegisterInstanceInfo::new("calc", id.clone())
                .with_lease(lease)
                .with_rest_endpoint(ServiceEndpoint::new("http://calc:8080"))
                .with_openapi_spec_hash(toolkit::directory::openapi_spec_hash(new_spec.as_bytes())),
        )
        .await
        .unwrap();

        sync_once(&provider, dir.as_ref(), fetcher.as_ref())
            .await
            .unwrap();

        assert!(registry.match_path("/calc/v1/sub").is_some());
        assert!(registry.match_path("/calc/v1/add").is_none());
        assert_eq!(registry.instance_count(), 1);
    }

    #[tokio::test]
    async fn sync_retains_routes_when_new_instance_fails_but_gear_still_present() {
        let mgr = Arc::new(GearManager::new());
        let dir: Arc<dyn DirectoryClient> = Arc::new(ManagerDirectoryClient::new(Arc::clone(&mgr)));
        let fetcher = MapFetcher::new();

        let (good, _) = register(
            dir.as_ref(),
            &fetcher,
            "calc",
            "http://calc:8080",
            public_spec("calc", "/calc/v1/add"),
        )
        .await;

        let registry = Arc::new(ProxyRegistry::new());
        let provider = ToolKitGatewayProvider::new(Arc::clone(&registry));
        sync_once(&provider, dir.as_ref(), fetcher.as_ref())
            .await
            .unwrap();
        assert!(registry.match_path("/calc/v1/add").is_some());
        assert!(registry.contains_instance(&GearName::from("calc"), &good));

        // The gear adds a second instance with an unparseable (schemeless) REST
        // endpoint, so that instance is skipped. The original valid instance must
        // remain active.
        register(
            dir.as_ref(),
            &fetcher,
            "calc",
            "/schemeless-uri",
            public_spec("calc", "/calc/v1/add"),
        )
        .await;
        sync_once(&provider, dir.as_ref(), fetcher.as_ref())
            .await
            .unwrap();

        assert!(registry.match_path("/calc/v1/add").is_some());
        assert!(registry.contains_gear(&GearName::from("calc")));
        assert!(registry.contains_instance(&GearName::from("calc"), &good));
    }

    #[tokio::test]
    async fn sync_skips_instances_without_rest_or_spec() {
        let mgr = Arc::new(GearManager::new());
        let dir: Arc<dyn DirectoryClient> = Arc::new(ManagerDirectoryClient::new(Arc::clone(&mgr)));
        let fetcher = MapFetcher::new();

        // gRPC-only gear: no REST endpoint / spec -> not proxied.
        dir.register_instance(
            RegisterInstanceInfo::new("worker", uuid::Uuid::new_v4().to_string())
                .with_grpc_services(vec![(
                    "worker.Svc".to_owned(),
                    ServiceEndpoint::new("http://worker:7000"),
                )]),
        )
        .await
        .unwrap();

        let registry = Arc::new(ProxyRegistry::new());
        let provider = ToolKitGatewayProvider::new(Arc::clone(&registry));
        sync_once(&provider, dir.as_ref(), fetcher.as_ref())
            .await
            .unwrap();

        assert_eq!(registry.instance_count(), 0);
    }

    #[tokio::test]
    async fn sync_skips_gear_with_rest_but_no_published_spec() {
        let mgr = Arc::new(GearManager::new());
        let dir: Arc<dyn DirectoryClient> = Arc::new(ManagerDirectoryClient::new(Arc::clone(&mgr)));
        let fetcher = MapFetcher::new();

        // The gear advertises a REST endpoint but never published an OpenAPI
        // document, so it carries no spec hash and is not proxyable: the edge
        // never even tries to fetch a document for it -> not proxied.
        dir.register_instance(
            RegisterInstanceInfo::new("specless", uuid::Uuid::new_v4().to_string())
                .with_rest_endpoint(ServiceEndpoint::new("http://specless:8080")),
        )
        .await
        .unwrap();

        let registry = Arc::new(ProxyRegistry::new());
        let provider = ToolKitGatewayProvider::new(Arc::clone(&registry));
        sync_once(&provider, dir.as_ref(), fetcher.as_ref())
            .await
            .unwrap();

        assert_eq!(registry.instance_count(), 0);
    }

    #[tokio::test]
    async fn sync_fetches_spec_lazily_from_slim_snapshot() {
        // The discovery snapshot never inlines the spec, yet the edge still
        // registers public routes by fetching the document from the instance's
        // `/.well-known/openapi.json` and verifying it against the advertised
        // hash on first discovery.
        let mgr = Arc::new(GearManager::new());
        let dir: Arc<dyn DirectoryClient> = Arc::new(ManagerDirectoryClient::new(Arc::clone(&mgr)));
        let fetcher = MapFetcher::new();

        register(
            dir.as_ref(),
            &fetcher,
            "calc",
            "http://calc:8080",
            public_spec("calc", "/calc/v1/add"),
        )
        .await;

        // Precondition: the snapshot is spec-less — it carries only the hash,
        // never the inlined document.
        let snapshot = dir.list_all_instances().await.unwrap();
        assert!(snapshot.iter().all(|i| i.openapi_spec_hash.is_some()));

        let registry = Arc::new(ProxyRegistry::new());
        let provider = ToolKitGatewayProvider::new(Arc::clone(&registry));
        sync_once(&provider, dir.as_ref(), fetcher.as_ref())
            .await
            .unwrap();

        assert!(registry.match_path("/calc/v1/add").is_some());
    }

    #[tokio::test]
    async fn sync_deregisters_only_one_instance_of_same_gear() {
        let mgr = Arc::new(GearManager::new());
        let dir: Arc<dyn DirectoryClient> = Arc::new(ManagerDirectoryClient::new(Arc::clone(&mgr)));
        let fetcher = MapFetcher::new();

        let (calc_a, calc_a_lease) = register(
            dir.as_ref(),
            &fetcher,
            "calc",
            "http://calc-a:8080",
            public_spec("calc", "/calc/v1/add"),
        )
        .await;
        let (calc_b, _) = register(
            dir.as_ref(),
            &fetcher,
            "calc",
            "http://calc-b:8080",
            public_spec("calc", "/calc/v1/add"),
        )
        .await;
        register(
            dir.as_ref(),
            &fetcher,
            "billing",
            "http://billing:9090",
            public_spec("billing", "/billing/v1/pay"),
        )
        .await;

        let registry = Arc::new(ProxyRegistry::new());
        let provider = ToolKitGatewayProvider::new(Arc::clone(&registry));
        sync_once(&provider, dir.as_ref(), fetcher.as_ref())
            .await
            .unwrap();

        assert!(registry.contains_instance(&GearName::from("calc"), &calc_a));
        assert!(registry.contains_instance(&GearName::from("calc"), &calc_b));
        assert_eq!(registry.instance_count(), 3);

        // Profile 3 selection: the gear resolves to a single, stable endpoint;
        // cross-replica load balancing is delegated to the gear's k8s Service
        // DNS, not performed in the proxy.
        let matched = registry.match_path("/calc/v1/add").expect("calc match");
        assert_eq!(matched.gear.as_str(), "calc");
        assert!(matches!(
            matched.endpoint.authority().as_str(),
            "calc-a:8080" | "calc-b:8080"
        ));
        assert!(registry.match_path("/billing/v1/pay").is_some());

        // Remove one calc instance; the gear stays routable via the surviving
        // instance and billing is untouched.
        dir.deregister_instance("calc", &calc_a, calc_a_lease)
            .await
            .unwrap();
        sync_once(&provider, dir.as_ref(), fetcher.as_ref())
            .await
            .unwrap();

        assert!(!registry.contains_instance(&GearName::from("calc"), &calc_a));
        assert!(registry.contains_instance(&GearName::from("calc"), &calc_b));
        assert!(registry.contains_gear(&GearName::from("calc")));
        assert_eq!(registry.instance_count(), 2);

        let remaining = registry
            .match_path("/calc/v1/add")
            .expect("calc still proxied");
        assert_eq!(remaining.endpoint.authority().as_str(), "calc-b:8080");
        assert!(registry.match_path("/billing/v1/pay").is_some());
    }

    #[tokio::test]
    async fn sync_withdraws_routes_on_first_successful_empty_snapshot() {
        let mgr = Arc::new(GearManager::new());
        let dir: Arc<dyn DirectoryClient> = Arc::new(ManagerDirectoryClient::new(Arc::clone(&mgr)));
        let fetcher = MapFetcher::new();

        let (calc, calc_lease) = register(
            dir.as_ref(),
            &fetcher,
            "calc",
            "http://calc:8080",
            public_spec("calc", "/calc/v1/add"),
        )
        .await;

        let registry = Arc::new(ProxyRegistry::new());
        let provider = ToolKitGatewayProvider::new(Arc::clone(&registry));
        sync_once(&provider, dir.as_ref(), fetcher.as_ref())
            .await
            .unwrap();
        assert!(registry.match_path("/calc/v1/add").is_some());
        assert_eq!(registry.instance_count(), 1);

        // The next successful snapshot contains no live registrations.
        dir.deregister_instance("calc", &calc, calc_lease)
            .await
            .unwrap();
        assert!(dir.list_all_instances().await.unwrap().is_empty());
        sync_once(&provider, dir.as_ref(), fetcher.as_ref())
            .await
            .unwrap();

        assert_eq!(registry.instance_count(), 0);
        assert!(registry.match_path("/calc/v1/add").is_none());
    }

    #[tokio::test]
    async fn sync_withdraws_routes_when_all_instances_are_draining() {
        // A non-empty directory snapshot whose only instance is draining must
        // withdraw the route before admitting new requests.
        let mgr = Arc::new(GearManager::new());
        let dir: Arc<dyn DirectoryClient> = Arc::new(ManagerDirectoryClient::new(Arc::clone(&mgr)));
        let fetcher = MapFetcher::new();

        let (calc, calc_lease) = register(
            dir.as_ref(),
            &fetcher,
            "calc",
            "http://calc:8080",
            public_spec("calc", "/calc/v1/add"),
        )
        .await;

        let registry = Arc::new(ProxyRegistry::new());
        let provider = ToolKitGatewayProvider::new(Arc::clone(&registry));
        sync_once(&provider, dir.as_ref(), fetcher.as_ref())
            .await
            .unwrap();
        assert_eq!(registry.instance_count(), 1);

        // The only instance flips to Draining (still observable in the snapshot).
        dir.heartbeat("calc", &calc, calc_lease, Some(ReportedState::Draining))
            .await
            .unwrap();
        sync_once(&provider, dir.as_ref(), fetcher.as_ref())
            .await
            .unwrap();

        assert_eq!(
            registry.instance_count(),
            0,
            "a draining-only snapshot withdraws its routes",
        );
        assert!(registry.match_path("/calc/v1/add").is_none());
    }

    #[tokio::test]
    async fn sync_prunes_normally_when_snapshot_nonempty() {
        // A snapshot that contains other registrations still prunes the missing one.
        let mgr = Arc::new(GearManager::new());
        let dir: Arc<dyn DirectoryClient> = Arc::new(ManagerDirectoryClient::new(Arc::clone(&mgr)));
        let fetcher = MapFetcher::new();

        let (calc, calc_lease) = register(
            dir.as_ref(),
            &fetcher,
            "calc",
            "http://calc:8080",
            public_spec("calc", "/calc/v1/add"),
        )
        .await;
        register(
            dir.as_ref(),
            &fetcher,
            "billing",
            "http://billing:9090",
            public_spec("billing", "/billing/v1/pay"),
        )
        .await;

        let registry = Arc::new(ProxyRegistry::new());
        let provider = ToolKitGatewayProvider::new(Arc::clone(&registry));
        sync_once(&provider, dir.as_ref(), fetcher.as_ref())
            .await
            .unwrap();
        assert_eq!(registry.instance_count(), 2);

        // calc disappears but billing remains: the snapshot is non-empty, so
        // calc is pruned as usual.
        dir.deregister_instance("calc", &calc, calc_lease)
            .await
            .unwrap();
        sync_once(&provider, dir.as_ref(), fetcher.as_ref())
            .await
            .unwrap();

        assert!(!registry.contains_gear(&GearName::from("calc")));
        assert!(registry.match_path("/billing/v1/pay").is_some());
        assert_eq!(registry.instance_count(), 1);
    }

    #[tokio::test]
    async fn spawn_loop_syncs_then_stops_on_cancel() {
        // Exercises the background loop end-to-end: the first interval tick
        // fires immediately and reconciles the directory into the registry;
        // cancelling then drives the loop to a clean stop.
        let mgr = Arc::new(GearManager::new());
        let dir: Arc<dyn DirectoryClient> = Arc::new(ManagerDirectoryClient::new(Arc::clone(&mgr)));
        let fetcher = MapFetcher::new();
        register(
            dir.as_ref(),
            &fetcher,
            "calc",
            "http://calc:8080",
            public_spec("calc", "/calc/v1/add"),
        )
        .await;

        let registry = Arc::new(ProxyRegistry::new());
        let provider: Arc<dyn GatewayProvider> =
            Arc::new(ToolKitGatewayProvider::new(Arc::clone(&registry)));
        let cancel = CancellationToken::new();
        let handle = spawn_directory_sync(
            provider,
            Arc::clone(&dir),
            Arc::clone(&fetcher) as Arc<dyn SpecFetcher>,
            Duration::from_secs(1),
            cancel.clone(),
        );

        // The first tick is immediate; wait for the reconcile to land.
        let mut synced = false;
        for _ in 0..100 {
            if registry.match_path("/calc/v1/add").is_some() {
                synced = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(synced, "background loop should reconcile on the first tick");

        cancel.cancel();
        handle.await.expect("sync loop joins cleanly after cancel");
    }

    #[tokio::test]
    async fn grpc_only_replica_does_not_keep_its_old_rest_templates() {
        let registry = Arc::new(ProxyRegistry::new());
        let provider = ToolKitGatewayProvider::new(Arc::clone(&registry));
        let fetcher = MapFetcher::new();
        let doc = public_spec("calc", "/calc/v1/add");
        let hash = toolkit::directory::openapi_spec_hash(doc.as_bytes());
        let mut a = instance_with_hash("calc", "http://a:8080", Some(&hash));
        a.instance_id = "a".to_owned();
        let mut b = instance_with_hash("calc", "http://b:8080", Some(&hash));
        b.instance_id = "b".to_owned();
        fetcher.set("http://a:8080", &doc);
        fetcher.set("http://b:8080", &doc);
        let mut state = SyncState::default();
        super::reconcile_snapshot(
            &provider,
            fetcher.as_ref(),
            vec![a.clone(), b.clone()],
            &mut state,
        )
        .await;
        assert_eq!(
            registry
                .match_path("/calc/v1/add")
                .unwrap()
                .endpoint
                .authority()
                .as_str(),
            "a:8080"
        );

        let grpc_only = a.with_rest_endpoint(None);
        for _ in 0..2 {
            super::reconcile_snapshot(
                &provider,
                fetcher.as_ref(),
                vec![grpc_only.clone(), b.clone()],
                &mut state,
            )
            .await;
            assert_eq!(
                registry
                    .match_path("/calc/v1/add")
                    .unwrap()
                    .endpoint
                    .authority()
                    .as_str(),
                "b:8080"
            );
            assert!(!registry.contains_instance(&GearName::from("calc"), "a"));
        }
    }

    #[tokio::test]
    async fn unchanged_snapshot_refreshes_cutoff_without_fetching_the_spec() {
        let registry = Arc::new(ProxyRegistry::new());
        let provider = ToolKitGatewayProvider::new(Arc::clone(&registry));
        let fetcher = MapFetcher::new();
        let uri = "http://calc:8080";
        let document = public_spec("calc", "/calc/v1/add");
        fetcher.set(uri, &document);
        let hash = toolkit::directory::openapi_spec_hash(document.as_bytes());
        let record = instance_with_hash("calc", uri, Some(&hash));
        let mut state = SyncState::default();

        super::reconcile_snapshot(
            &provider,
            fetcher.as_ref(),
            vec![record.clone().with_rest_endpoint(Some(
                ServiceEndpoint::new(uri).with_route_cutoff(Some(std::time::Instant::now())),
            ))],
            &mut state,
        )
        .await;
        assert!(registry.match_path("/calc/v1/add").is_none());

        super::reconcile_snapshot(
            &provider,
            fetcher.as_ref(),
            vec![record.with_rest_endpoint(
                Some(
                    ServiceEndpoint::new(uri).with_route_cutoff(Some(
                        std::time::Instant::now() + Duration::from_secs(30),
                    )),
                ),
            )],
            &mut state,
        )
        .await;
        assert!(registry.match_path("/calc/v1/add").is_some());
        assert_eq!(fetcher.fetch_count(), 1);
    }

    #[tokio::test]
    async fn sync_skips_rebuild_when_snapshot_unchanged() {
        // Two consecutive polls of an unchanged directory: the first reconciles
        // (apply_snapshot runs); the second must be skipped via the spec-hash
        // fingerprint — no re-fetch, no router rebuild — while routes remain.
        let mgr = Arc::new(GearManager::new());
        let dir: Arc<dyn DirectoryClient> = Arc::new(ManagerDirectoryClient::new(Arc::clone(&mgr)));
        let fetcher = MapFetcher::new();
        register(
            dir.as_ref(),
            &fetcher,
            "calc",
            "http://calc:8080",
            public_spec("calc", "/calc/v1/add"),
        )
        .await;

        let registry = Arc::new(ProxyRegistry::new());
        let (provider, applies) = CountingProvider::new(Arc::clone(&registry));
        let mut state = SyncState::default();

        sync_once_stateful(&provider, dir.as_ref(), fetcher.as_ref(), &mut state)
            .await
            .unwrap();
        assert_eq!(applies.load(Ordering::SeqCst), 1, "first poll reconciles");
        assert!(registry.match_path("/calc/v1/add").is_some());

        sync_once_stateful(&provider, dir.as_ref(), fetcher.as_ref(), &mut state)
            .await
            .unwrap();
        assert_eq!(
            applies.load(Ordering::SeqCst),
            1,
            "unchanged second poll is skipped (no rebuild)"
        );
        assert!(registry.match_path("/calc/v1/add").is_some());
    }

    #[tokio::test]
    async fn sync_reapplies_after_spec_change() {
        // A spec change flips the directory's content hash, so the fingerprint
        // differs and the next poll reconciles rather than skipping.
        let mgr = Arc::new(GearManager::new());
        let dir: Arc<dyn DirectoryClient> = Arc::new(ManagerDirectoryClient::new(Arc::clone(&mgr)));
        let fetcher = MapFetcher::new();
        let (id, lease) = register(
            dir.as_ref(),
            &fetcher,
            "calc",
            "http://calc:8080",
            public_spec("calc", "/calc/v1/add"),
        )
        .await;

        let registry = Arc::new(ProxyRegistry::new());
        let (provider, applies) = CountingProvider::new(Arc::clone(&registry));
        let mut state = SyncState::default();

        sync_once_stateful(&provider, dir.as_ref(), fetcher.as_ref(), &mut state)
            .await
            .unwrap();
        assert_eq!(applies.load(Ordering::SeqCst), 1);

        // Re-publish a changed document for the same instance.
        let new_spec = public_spec("calc", "/calc/v1/sub");
        fetcher.set("http://calc:8080", &new_spec);
        dir.register_instance(
            RegisterInstanceInfo::new("calc", id)
                .with_lease(lease)
                .with_rest_endpoint(ServiceEndpoint::new("http://calc:8080"))
                .with_openapi_spec_hash(toolkit::directory::openapi_spec_hash(new_spec.as_bytes())),
        )
        .await
        .unwrap();

        sync_once_stateful(&provider, dir.as_ref(), fetcher.as_ref(), &mut state)
            .await
            .unwrap();
        assert_eq!(
            applies.load(Ordering::SeqCst),
            2,
            "changed spec hash forces a reconcile"
        );
        assert!(registry.match_path("/calc/v1/sub").is_some());
        assert!(registry.match_path("/calc/v1/add").is_none());
    }

    #[tokio::test]
    async fn sync_retries_when_snapshot_unchanged_but_last_pass_incomplete() {
        // If a proxyable instance fails to resolve (here: an unparseable REST
        // endpoint), the fingerprint must NOT be cached, so an unchanged next
        // poll still reconciles rather than skipping the never-applied instance.
        let mgr = Arc::new(GearManager::new());
        let dir: Arc<dyn DirectoryClient> = Arc::new(ManagerDirectoryClient::new(Arc::clone(&mgr)));
        let fetcher = MapFetcher::new();
        register(
            dir.as_ref(),
            &fetcher,
            "calc",
            "/schemeless-uri",
            public_spec("calc", "/calc/v1/add"),
        )
        .await;

        let registry = Arc::new(ProxyRegistry::new());
        let (provider, applies) = CountingProvider::new(Arc::clone(&registry));
        let mut state = SyncState::default();

        sync_once_stateful(&provider, dir.as_ref(), fetcher.as_ref(), &mut state)
            .await
            .unwrap();
        assert_eq!(applies.load(Ordering::SeqCst), 1);
        assert!(
            state.last_applied.is_none(),
            "incomplete pass is not cached"
        );

        sync_once_stateful(&provider, dir.as_ref(), fetcher.as_ref(), &mut state)
            .await
            .unwrap();
        assert_eq!(
            applies.load(Ordering::SeqCst),
            2,
            "unresolved proxyable instance forces a retry next poll"
        );
    }

    fn instance_with_hash(gear: &str, uri: &str, hash: Option<&str>) -> ServiceInstanceInfo {
        ServiceInstanceInfo::new(gear, "inst-1")
            .with_endpoint(Some(ServiceEndpoint::new(uri)))
            .with_rest_endpoint(Some(ServiceEndpoint::new(uri)))
            .with_openapi_spec_hash(hash.map(ToOwned::to_owned))
    }

    #[test]
    fn snapshot_fingerprint_is_stable_and_change_sensitive() {
        let a = vec![instance_with_hash("calc", "http://calc:8080", Some("h1"))];
        let a_again = vec![instance_with_hash("calc", "http://calc:8080", Some("h1"))];
        let changed = vec![instance_with_hash("calc", "http://calc:8080", Some("h2"))];

        assert_eq!(
            snapshot_fingerprint(&a),
            snapshot_fingerprint(&a_again),
            "identical snapshots fingerprint equally"
        );
        assert_ne!(
            snapshot_fingerprint(&a),
            snapshot_fingerprint(&changed),
            "a changed spec hash changes the fingerprint"
        );
    }

    #[tokio::test]
    async fn edge_builds_routes_from_document_fetched_from_instance() {
        // A worker advertises only the hash; the edge fetches the document from
        // the instance, verifies it, and builds the gear's public routes.
        let mgr = Arc::new(GearManager::new());
        let dir: Arc<dyn DirectoryClient> = Arc::new(ManagerDirectoryClient::new(Arc::clone(&mgr)));
        let fetcher = MapFetcher::new();
        register(
            dir.as_ref(),
            &fetcher,
            "calc",
            "http://calc:8080",
            public_spec("calc", "/calc/v1/add"),
        )
        .await;

        // The snapshot carries only the hash, never the document.
        let snapshot = dir.list_all_instances().await.unwrap();
        assert!(snapshot.iter().all(|i| i.openapi_spec_hash.is_some()));

        let registry = Arc::new(ProxyRegistry::new());
        let provider = ToolKitGatewayProvider::new(Arc::clone(&registry));
        sync_once(&provider, dir.as_ref(), fetcher.as_ref())
            .await
            .unwrap();

        assert!(registry.match_path("/calc/v1/add").is_some());
        assert_eq!(fetcher.fetch_count(), 1, "the document is fetched once");
    }

    #[tokio::test]
    async fn new_hash_fetched_once_unchanged_hash_never_refetched() {
        // One persistent fetcher + state across polls: a newly-seen hash is
        // fetched exactly once; an unchanged hash is never fetched again.
        let mgr = Arc::new(GearManager::new());
        let dir: Arc<dyn DirectoryClient> = Arc::new(ManagerDirectoryClient::new(Arc::clone(&mgr)));
        let fetcher = MapFetcher::new();
        register(
            dir.as_ref(),
            &fetcher,
            "calc",
            "http://calc:8080",
            public_spec("calc", "/calc/v1/add"),
        )
        .await;

        let registry = Arc::new(ProxyRegistry::new());
        let provider = ToolKitGatewayProvider::new(Arc::clone(&registry));
        let mut state = SyncState::default();

        sync_once_stateful(&provider, dir.as_ref(), fetcher.as_ref(), &mut state)
            .await
            .unwrap();
        assert_eq!(fetcher.fetch_count(), 1, "calc's document fetched once");

        // A second gear changes the snapshot, forcing a full pass. calc's hash
        // is already cached, so only billing's document is fetched.
        register(
            dir.as_ref(),
            &fetcher,
            "billing",
            "http://billing:9090",
            public_spec("billing", "/billing/v1/pay"),
        )
        .await;
        sync_once_stateful(&provider, dir.as_ref(), fetcher.as_ref(), &mut state)
            .await
            .unwrap();
        assert_eq!(
            fetcher.fetch_count(),
            2,
            "only the new hash is fetched; calc's cached hash is not re-fetched"
        );

        // An unchanged snapshot is skipped entirely: no fetch at all.
        sync_once_stateful(&provider, dir.as_ref(), fetcher.as_ref(), &mut state)
            .await
            .unwrap();
        assert_eq!(
            fetcher.fetch_count(),
            2,
            "an unchanged snapshot triggers no fetch"
        );
    }

    #[tokio::test]
    async fn hash_mismatch_keeps_previous_routes() {
        // During a rolling upgrade a Service VIP can answer the fetch from a pod
        // serving a different document than the advertised hash. On mismatch the
        // edge keeps the gear's previous routes and retries next poll.
        let mgr = Arc::new(GearManager::new());
        let dir: Arc<dyn DirectoryClient> = Arc::new(ManagerDirectoryClient::new(Arc::clone(&mgr)));
        let fetcher = MapFetcher::new();

        let (instance_id, lease) = register(
            dir.as_ref(),
            &fetcher,
            "calc",
            "http://calc:8080",
            public_spec("calc", "/calc/v1/add"),
        )
        .await;

        let registry = Arc::new(ProxyRegistry::new());
        let provider = ToolKitGatewayProvider::new(Arc::clone(&registry));
        let mut state = SyncState::default();
        sync_once_stateful(&provider, dir.as_ref(), fetcher.as_ref(), &mut state)
            .await
            .unwrap();
        assert!(registry.match_path("/calc/v1/add").is_some());

        // The instance now advertises the hash of a *new* document, but the
        // fetch still returns the old one (a stale pod): a hash mismatch.
        let new_spec = public_spec("calc", "/calc/v1/sub");
        let new_hash = toolkit::directory::openapi_spec_hash(new_spec.as_bytes());
        dir.register_instance(
            RegisterInstanceInfo::new("calc", instance_id)
                .with_lease(lease)
                .with_rest_endpoint(ServiceEndpoint::new("http://calc:8080"))
                .with_openapi_spec_hash(new_hash),
        )
        .await
        .unwrap();

        sync_once_stateful(&provider, dir.as_ref(), fetcher.as_ref(), &mut state)
            .await
            .unwrap();

        assert!(
            registry.match_path("/calc/v1/add").is_some(),
            "previous routes are kept on a hash mismatch"
        );
        assert!(
            registry.match_path("/calc/v1/sub").is_none(),
            "unverified routes are not built on a hash mismatch"
        );
        assert!(
            state.last_applied.is_none(),
            "a mismatch leaves the pass incomplete so it retries next poll"
        );

        fetcher.set("http://calc:8080", &new_spec);
        sync_once_stateful(&provider, dir.as_ref(), fetcher.as_ref(), &mut state)
            .await
            .unwrap();
        assert!(registry.match_path("/calc/v1/sub").is_some());
        assert!(registry.match_path("/calc/v1/add").is_none());
    }
}
