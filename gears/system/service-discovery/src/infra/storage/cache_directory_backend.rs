use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(any(
    feature = "storage-k8s",
    feature = "storage-postgres",
    feature = "storage-redis"
))]
use anyhow::Context;
use async_trait::async_trait;
use cf_system_sdks::directory::{
    DirectoryExpiredRegistrationSession, DirectoryInvalidArgument, registration_session_expires_at,
};
use cluster_sdk::cache::{
    CacheConsistency, CacheEntry, CacheEvent, CacheWatchEvent, ClusterCacheBackend,
    PollingPrefixWatch, PutRequest, Ttl,
};
use futures_util::stream;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use toolkit::directory::RegistrationLease;
use toolkit::runtime::{
    Endpoint, GearInstance, GrpcServiceNameConflict, ReportedState, ScopedContractPolicy,
};
#[cfg(any(
    feature = "storage-k8s",
    feature = "storage-postgres",
    feature = "storage-redis"
))]
use toolkit::var_expand::ExpandVars;
use uuid::Uuid;

use crate::config::{StorageBackend, StorageConfig};
use crate::directory_backend::{
    ClaimOwner, DirectoryBackend, DirectoryBackendError, DirectoryChange, DirectoryChangeStream,
    DirectoryRecord, RegistrationRequest, ServiceClaim,
};

/// Owns the selected shared storage plugin.
pub enum StoragePluginHandle {
    /// Kubernetes cache plugin.
    #[cfg(feature = "storage-k8s")]
    K8s(k8s_cluster_plugin::K8sCacheHandle),
    /// PostgreSQL cache plugin.
    #[cfg(feature = "storage-postgres")]
    Postgres(postgres_cluster_plugin::PostgresClusterHandle),
    /// Redis cache plugin.
    #[cfg(feature = "storage-redis")]
    Redis(redis_cluster_plugin::RedisClusterHandle),
}

impl StoragePluginHandle {
    /// Stops the selected storage plugin.
    #[cfg_attr(
        not(any(
            feature = "storage-k8s",
            feature = "storage-postgres",
            feature = "storage-redis"
        )),
        expect(
            clippy::unused_async,
            reason = "without a storage feature the enum has no variant and nothing to await; \
                      the signature stays the same for every feature set"
        )
    )]
    pub async fn stop(self) {
        match self {
            #[cfg(feature = "storage-k8s")]
            Self::K8s(handle) => handle.stop().await,
            #[cfg(feature = "storage-postgres")]
            Self::Postgres(handle) => handle.stop().await,
            #[cfg(feature = "storage-redis")]
            Self::Redis(handle) => handle.stop().await,
        }
    }
}

/// Builds the configured shared backend, or returns `None` for in-memory storage.
///
/// # Errors
/// Returns an error if the backend is unavailable or its configuration or startup fails.
pub async fn build_selected_backend(
    config: StorageConfig,
    grace: Duration,
    scoped: Arc<ScopedContractPolicy>,
) -> anyhow::Result<Option<(Arc<dyn DirectoryBackend>, StoragePluginHandle)>> {
    #[cfg(not(any(
        feature = "storage-k8s",
        feature = "storage-postgres",
        feature = "storage-redis"
    )))]
    let _ = (&config.k8s, &config.postgres, &config.redis, grace, &scoped);
    match config.backend {
        StorageBackend::Memory => Ok(None),
        StorageBackend::K8s => {
            #[cfg(feature = "storage-k8s")]
            {
                let value = config
                    .k8s
                    .ok_or_else(|| anyhow::anyhow!("storage.k8s is required for backend: k8s"))?;
                let mut plugin_config: k8s_cluster_plugin::K8sCacheConfig =
                    serde_json::from_value(value).context("invalid storage.k8s configuration")?;
                plugin_config
                    .expand_vars()
                    .context("failed to expand storage.k8s environment variables")?;
                let handle = k8s_cluster_plugin::K8sCachePlugin::builder(plugin_config)
                    .build_and_start()
                    .await
                    .context("failed to start Kubernetes cache plugin")?;
                started_directory_backend(
                    handle.cache(),
                    StoragePluginHandle::K8s(handle),
                    grace,
                    scoped,
                )
                .await
                .map(Some)
            }
            #[cfg(not(feature = "storage-k8s"))]
            {
                let _ = config;
                anyhow::bail!("storage backend 'k8s' is unavailable; enable storage-k8s")
            }
        }
        StorageBackend::Postgres => {
            #[cfg(feature = "storage-postgres")]
            {
                let value = config.postgres.ok_or_else(|| {
                    anyhow::anyhow!("storage.postgres is required for backend: postgres")
                })?;
                let mut plugin_config: postgres_cluster_plugin::PostgresClusterConfig =
                    serde_json::from_value(value)
                        .context("invalid storage.postgres configuration")?;
                plugin_config
                    .expand_vars()
                    .context("failed to expand storage.postgres environment variables")?;
                let handle = postgres_cluster_plugin::PostgresClusterPlugin::builder(plugin_config)
                    .build_and_start()
                    .await
                    .context("failed to start Postgres cache plugin")?;
                started_directory_backend(
                    handle.cache(),
                    StoragePluginHandle::Postgres(handle),
                    grace,
                    scoped,
                )
                .await
                .map(Some)
            }
            #[cfg(not(feature = "storage-postgres"))]
            {
                let _ = config;
                anyhow::bail!("storage backend 'postgres' is unavailable; enable storage-postgres")
            }
        }
        StorageBackend::Redis => {
            #[cfg(feature = "storage-redis")]
            {
                let mut value = config.redis.ok_or_else(|| {
                    anyhow::anyhow!("storage.redis is required for backend: redis")
                })?;
                if let Some(fields) = value.as_object_mut() {
                    fields
                        .entry("value_watch_notifications")
                        .or_insert(serde_json::Value::Bool(true));
                }
                let mut plugin_config: redis_cluster_plugin::RedisClusterConfig =
                    serde_json::from_value(value).context("invalid storage.redis configuration")?;
                plugin_config
                    .expand_vars()
                    .context("failed to expand storage.redis environment variables")?;
                anyhow::ensure!(
                    plugin_config.wait_replicas.unwrap_or(0) == 0,
                    "storage.redis.wait_replicas must be zero or omitted: directory storage requires a single Redis node without replicas"
                );
                let handle = redis_cluster_plugin::RedisClusterPlugin::builder(plugin_config)
                    .build_and_start()
                    .await
                    .context("failed to start Redis cache plugin")?;
                started_directory_backend(
                    handle.cache(),
                    StoragePluginHandle::Redis(handle),
                    grace,
                    scoped,
                )
                .await
                .map(Some)
            }
            #[cfg(not(feature = "storage-redis"))]
            {
                let _ = config;
                anyhow::bail!("storage backend 'redis' is unavailable; enable storage-redis")
            }
        }
    }
}

#[cfg(any(
    feature = "storage-k8s",
    feature = "storage-postgres",
    feature = "storage-redis"
))]
async fn started_directory_backend(
    cache: Arc<dyn ClusterCacheBackend>,
    handle: StoragePluginHandle,
    grace: Duration,
    scoped: Arc<ScopedContractPolicy>,
) -> anyhow::Result<(Arc<dyn DirectoryBackend>, StoragePluginHandle)> {
    match CacheDirectoryBackend::new(cache, grace) {
        Ok(backend) => Ok((Arc::new(backend.with_scoped_contracts(scoped)), handle)),
        Err(error) => {
            handle.stop().await;
            Err(error.into())
        }
    }
}

const PREFIX: &str = "directory/";
const INSTANCE_PREFIX: &str = "directory/inst/";
const LEASE_PREFIX: &str = "directory/lease/";
const GENERATION_SEQUENCE_PREFIX: &str = "directory/generation-sequence/";
const SESSION_PREFIX: &str = "directory/session/";
const CLAIM_PREFIX: &str = "directory/claim/";
const PREFIX_POLL_INTERVAL: Duration = Duration::from_millis(250);
const MAX_CAS_RETRIES: usize = 16;
const CLAIM_RESERVATION_TTL: Duration = Duration::from_secs(60);
/// The end of the year 9999: a reservation time that never expires in practice
/// and that `SystemTime` can represent on every platform.
const SHARED_CLAIM_STARTED_AT_MS: u64 = 253_402_300_799_000;
// A replica can close a lease after its clock has passed the cutoff by the
// deployment's maximum clock skew. Cache TTL is only a reclamation backstop.
const CLOSURE_CLOCK_MARGIN: Duration = Duration::from_secs(1);
const LEASE_RETENTION_MARGIN: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredInstance {
    gear: String,
    instance_id: Uuid,
    control: Option<String>,
    grpc_services: BTreeMap<String, String>,
    version: Option<String>,
    rest_endpoint: Option<String>,
    openapi_spec_hash: Option<String>,
    labels: BTreeMap<String, String>,
    reported_state: ReportedValue,
    generation: u64,
    #[serde(default)]
    session_id: Uuid,
    #[serde(default)]
    lease_id: Uuid,
    #[serde(default)]
    registration_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    publication_fence: Option<u64>,
}

impl StoredInstance {
    fn owner(&self) -> RegistrationLease {
        RegistrationLease {
            session_id: self.session_id,
            lease_id: self.lease_id,
            generation: self.generation,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReportedValue {
    Starting,
    Serving,
    Draining,
}

impl From<ReportedState> for ReportedValue {
    fn from(value: ReportedState) -> Self {
        match value {
            ReportedState::Starting => Self::Starting,
            ReportedState::Serving => Self::Serving,
            ReportedState::Draining => Self::Draining,
        }
    }
}

impl From<ReportedValue> for ReportedState {
    fn from(value: ReportedValue) -> Self {
        match value {
            ReportedValue::Starting => Self::Starting,
            ReportedValue::Serving => Self::Serving,
            ReportedValue::Draining => Self::Draining,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct StoredLease {
    #[serde(default)]
    session_id: Uuid,
    #[serde(default)]
    lease_id: Uuid,
    generation: u64,
    revision: u64,
    // Identifies the current registration. An older stored lease without the marker
    // uses the full refresh path until its next registration.
    #[serde(default)]
    registration_revision: u64,
    // Distinguishes live writes racing to acquire the same revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    registration_attempt: Option<Uuid>,
    lease_expires_at_ms: u64,
    reported_state: ReportedValue,
}

impl StoredLease {
    fn owner(self) -> RegistrationLease {
        RegistrationLease {
            session_id: self.session_id,
            generation: self.generation,
            lease_id: self.lease_id,
        }
    }

    fn cutoff(self, grace: Duration) -> Result<SystemTime, DirectoryBackendError> {
        from_millis(self.lease_expires_at_ms)?
            .checked_add(grace)
            .ok_or_else(|| unavailable(anyhow::anyhow!("lease cutoff overflow")))
    }

    fn is_live(self, grace: Duration, now: SystemTime) -> Result<bool, DirectoryBackendError> {
        Ok(self.cutoff(grace)? > now)
    }

    fn can_close(self, grace: Duration, now: SystemTime) -> Result<bool, DirectoryBackendError> {
        let cutoff = self.cutoff(grace)?;
        Ok(now
            .checked_sub(CLOSURE_CLOCK_MARGIN)
            .is_some_and(|earliest| earliest >= cutoff))
    }
}

#[derive(Clone, Copy)]
struct LeaseWriteOptions {
    session_id: Uuid,
    lease_id: Uuid,
    preserve_existing: bool,
    ttl: Duration,
    grace: Duration,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum SessionReceipt {
    Pending {
        attempt_id: Uuid,
        deadline_ms: u64,
        retain_until_ms: u64,
    },
    Acquired,
    Abandoned,
}

impl SessionReceipt {
    fn decode(value: &[u8]) -> Result<Self, DirectoryBackendError> {
        // Older pre-release writes used a consumed marker.
        if value == b"1" {
            return Ok(Self::Acquired);
        }
        CacheDirectoryBackend::decode(value)
    }
}

struct PendingSession {
    key: String,
    value: Vec<u8>,
    deadline_ms: u64,
    retention_until: SystemTime,
}

impl PendingSession {
    fn ttl(&self) -> Ttl {
        Ttl::Of(
            self.retention_until
                .duration_since(SystemTime::now())
                .unwrap_or_default(),
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum StoredClaim {
    Stable {
        owner: String,
    },
    Pending {
        owner: String,
        previous_owner: Option<String>,
        token: Uuid,
        started_at_ms: u64,
        /// Marks a [shared](StoredClaim::shared) claim, not a reservation.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        shared: bool,
    },
}

impl StoredClaim {
    /// The claim of a scoped service, held by all its configured publishers.
    ///
    /// A replica that predates shared claims ignores the marker. It then sees a
    /// reservation by an unnamed gear that never expires, so it hides the
    /// service, refuses to register it and leaves the claim alone. The value is
    /// constant, so concurrent publishers write the same bytes.
    fn shared() -> Self {
        Self::Pending {
            owner: String::new(),
            previous_owner: None,
            token: Uuid::nil(),
            started_at_ms: SHARED_CLAIM_STARTED_AT_MS,
            shared: true,
        }
    }

    fn vacant() -> Self {
        Self::Stable {
            owner: String::new(),
        }
    }

    fn is_shared(&self) -> bool {
        matches!(self, Self::Pending { shared: true, .. })
    }

    fn settled_owner(&self) -> ClaimOwner {
        match self {
            Self::Pending { shared: true, .. } => ClaimOwner::Shared,
            Self::Stable { owner } if !owner.is_empty() => ClaimOwner::Gear(owner.clone()),
            Self::Stable { .. } | Self::Pending { .. } => ClaimOwner::Unclaimed,
        }
    }

    /// The gears that hold, reserve or would regain this claim.
    fn holders(&self) -> impl Iterator<Item = &str> {
        let (owner, previous) = match self {
            Self::Stable { owner } => (owner, None),
            Self::Pending {
                owner,
                previous_owner,
                ..
            } => (owner, previous_owner.as_ref()),
        };
        std::iter::once(owner)
            .chain(previous)
            .map(String::as_str)
            .filter(|holder| !holder.is_empty())
    }
}

type InstanceKey = (String, Uuid);
/// Keep the CAS hint and its metadata under the same generation fence.
struct CachedRegistration {
    entry: CacheEntry,
    lease: StoredLease,
    instance: Option<StoredInstance>,
}

#[derive(Clone)]
struct ClaimReservation {
    key: String,
    owner: String,
    pending_version: u64,
    previous_value: Vec<u8>,
}

/// Last claim-filtered record observed by one change subscription.
struct FeedRecord {
    record: DirectoryRecord,
}

/// Shared directory implementation over a linearizable cluster cache.
#[derive(Clone)]
pub struct CacheDirectoryBackend {
    cache: Arc<dyn ClusterCacheBackend>,
    registrations: Arc<Mutex<HashMap<InstanceKey, CachedRegistration>>>,
    /// Claim-filtered starting point for the next feed poll after a snapshot.
    snapshot: Arc<Mutex<Vec<DirectoryRecord>>>,
    grace: Duration,
    /// Services that several gears may publish at the same time.
    scoped: Arc<ScopedContractPolicy>,
}

impl CacheDirectoryBackend {
    /// Creates a directory backend over a linearizable cluster cache.
    ///
    /// # Errors
    /// Returns an error if the cache does not provide linearizable consistency.
    pub fn new(
        cache: Arc<dyn ClusterCacheBackend>,
        grace: Duration,
    ) -> Result<Self, DirectoryBackendError> {
        if cache.consistency() != CacheConsistency::Linearizable {
            return Err(unavailable(anyhow::anyhow!(
                "service-discovery requires a linearizable cache; {} is {:?}",
                cache.provider_name(),
                cache.consistency()
            )));
        }
        Ok(Self {
            cache,
            registrations: Arc::new(Mutex::new(HashMap::new())),
            snapshot: Arc::new(Mutex::new(Vec::new())),
            grace,
            scoped: Arc::default(),
        })
    }

    /// Share the gRPC services named in `policy` between their publishers.
    /// Every replica of one store must use the same policy.
    #[must_use]
    pub fn with_scoped_contracts(mut self, policy: Arc<ScopedContractPolicy>) -> Self {
        self.scoped = policy;
        self
    }

    fn check_deadline_clock(&self) -> Result<(), DirectoryBackendError> {
        if self.cache.deadline_clock_trusted() {
            Ok(())
        } else {
            Err(unavailable(anyhow::anyhow!(
                "directory deadline clock is untrusted"
            )))
        }
    }

    fn trusted_now(&self) -> Result<SystemTime, DirectoryBackendError> {
        let now = SystemTime::now();
        self.check_deadline_clock()?;
        Ok(now)
    }

    fn cache_error(error: cluster_sdk::ClusterError) -> DirectoryBackendError {
        unavailable(anyhow::Error::new(error))
    }

    fn log_cleanup_error(key: &str, error: &cluster_sdk::ClusterError) {
        if !matches!(error, cluster_sdk::ClusterError::CasConflict { .. }) {
            tracing::warn!(%key, %error, "failed to clean up service-discovery cache state");
        }
    }

    async fn remember_lease(
        &self,
        key: InstanceKey,
        entry: CacheEntry,
        lease: StoredLease,
        instance: Option<StoredInstance>,
    ) {
        let mut registrations = self.registrations.lock().await;
        let current = registrations.get_mut(&key);
        if let Some(current) = current
            && current.lease.owner() == lease.owner()
        {
            if current.lease.revision <= lease.revision {
                current.entry = entry;
                current.lease = lease;
                if let Some(instance) = instance
                    && current.instance.as_ref().is_none_or(|held| {
                        held.registration_revision <= instance.registration_revision
                    })
                {
                    current.instance = Some(instance);
                }
            } else if current.instance.is_none()
                && current.lease.registration_revision == lease.registration_revision
            {
                // A heartbeat advanced the lease before its registration
                // finished caching unchanged metadata for this generation.
                current.instance = instance;
            }
        } else if registrations
            .get(&key)
            .is_none_or(|current| current.lease.generation < lease.generation)
        {
            registrations.insert(
                key,
                CachedRegistration {
                    entry,
                    lease,
                    instance,
                },
            );
        }
    }

    async fn forget_generation(&self, key: &InstanceKey, generation: u64) {
        let mut registrations = self.registrations.lock().await;
        if registrations
            .get(key)
            .is_some_and(|cached| cached.lease.generation == generation)
        {
            registrations.remove(key);
        }
    }

    async fn prune_cached_leases(&self, grace: Duration, now: SystemTime) {
        self.registrations.lock().await.retain(|_, cached| {
            from_millis(cached.lease.lease_expires_at_ms)
                .ok()
                .and_then(|deadline| deadline.checked_add(grace))
                .is_some_and(|deadline| deadline > now)
        });
    }

    async fn cached_registration(&self, key: &InstanceKey) -> Option<(StoredInstance, CacheEntry)> {
        let registrations = self.registrations.lock().await;
        let cached = registrations.get(key)?;
        Some((cached.instance.clone()?, cached.entry.clone()))
    }

    async fn get_entry(&self, key: &str) -> Result<Option<CacheEntry>, DirectoryBackendError> {
        self.cache.get(key).await.map_err(Self::cache_error)
    }

    async fn scan(&self, prefix: &str) -> Result<Vec<String>, DirectoryBackendError> {
        self.cache
            .scan_prefix(prefix)
            .await
            .map_err(Self::cache_error)
    }

    fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, DirectoryBackendError> {
        serde_json::to_vec(value).map_err(|error| unavailable(error.into()))
    }

    fn decode<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, DirectoryBackendError> {
        serde_json::from_slice(bytes).map_err(|error| unavailable(error.into()))
    }

    fn instance_prefix_for_gear(gear: &str) -> String {
        format!("{INSTANCE_PREFIX}{}/", hex(gear.as_bytes()))
    }

    fn instance_key(gear: &str, instance_id: Uuid) -> String {
        format!(
            "{INSTANCE_PREFIX}{}/{}/",
            hex(gear.as_bytes()),
            instance_id.simple()
        )
        .trim_end_matches('/')
        .to_owned()
    }

    fn lease_key(gear: &str, instance_id: Uuid) -> String {
        format!(
            "{LEASE_PREFIX}{}/{}/",
            hex(gear.as_bytes()),
            instance_id.simple()
        )
        .trim_end_matches('/')
        .to_owned()
    }

    fn claim_key(service: &str) -> String {
        format!("{CLAIM_PREFIX}{}", hex(service.as_bytes()))
    }

    async fn load_instance(
        &self,
        gear: &str,
        instance_id: Uuid,
    ) -> Result<Option<(StoredInstance, StoredLease, CacheEntry, Vec<u8>)>, DirectoryBackendError>
    {
        let instance_key = Self::instance_key(gear, instance_id);
        let lease_key = Self::lease_key(gear, instance_id);
        let Some(instance_entry) = self.get_entry(&instance_key).await? else {
            return Ok(None);
        };
        let mut stored: StoredInstance = Self::decode(&instance_entry.value)?;
        let Some(lease_entry) = self.get_entry(&lease_key).await? else {
            return Ok(None);
        };
        let lease: StoredLease = Self::decode(&lease_entry.value)?;
        if stored.owner() != lease.owner() {
            return Ok(None);
        }
        stored.reported_state = lease.reported_state;
        self.remember_lease(
            (gear.to_owned(), instance_id),
            lease_entry.clone(),
            lease,
            Some(stored.clone()),
        )
        .await;
        Ok(Some((stored, lease, lease_entry, instance_entry.value)))
    }

    async fn load_records(
        &self,
        filter_claims: bool,
    ) -> Result<Vec<DirectoryRecord>, DirectoryBackendError> {
        let keys = self.scan(INSTANCE_PREFIX).await?;
        let mut records = Vec::new();
        for key in keys {
            let Some((gear, instance_id)) = parse_instance_key(&key) else {
                continue;
            };
            let Some((stored, lease, lease_entry, _)) =
                self.load_instance(&gear, instance_id).await?
            else {
                continue;
            };
            let expires_at = from_millis(lease.lease_expires_at_ms)?;
            let mut instance = to_gear_instance(&stored);
            let claims = if filter_claims {
                self.filter_services(&mut instance).await?
            } else {
                Arc::default()
            };
            let record = DirectoryRecord {
                instance: Arc::new(instance),
                session_id: lease.session_id,
                lease_id: lease.lease_id,
                generation: lease.generation,
                revision: lease.revision,
                registration_revision: stored.registration_revision,
                lease_expires_at: expires_at,
                claims,
            };
            if lease_entry.version == 0 {
                return Err(unavailable(anyhow::anyhow!(
                    "cache returned version zero for lease key {key}"
                )));
            }
            records.push(record);
        }
        Ok(records)
    }

    /// The one gear that owns `service`, if its claim is settled and exclusive.
    #[cfg(test)]
    async fn claim_owner(&self, service: &str) -> Result<Option<String>, DirectoryBackendError> {
        Ok(match self.observe_claim(service).await?.1 {
            ClaimOwner::Gear(owner) => Some(owner),
            ClaimOwner::Unclaimed | ClaimOwner::Shared => None,
        })
    }

    async fn observe_claim(
        &self,
        service: &str,
    ) -> Result<(u64, ClaimOwner), DirectoryBackendError> {
        let Some(entry) = self.get_entry(&Self::claim_key(service)).await? else {
            return Ok((0, ClaimOwner::Unclaimed));
        };
        let owner = Self::decode::<StoredClaim>(&entry.value)?.settled_owner();
        Ok((entry.version, owner))
    }

    /// Whether `owner` lets `gear` advertise `service` under this replica's policy.
    fn admits(&self, owner: &ClaimOwner, service: &str, gear: &str) -> bool {
        owner.admits(service, gear, &self.scoped)
    }

    async fn claim_matches_registration(
        &self,
        service: &str,
        gear: &str,
    ) -> Result<bool, DirectoryBackendError> {
        let Some(entry) = self.get_entry(&Self::claim_key(service)).await? else {
            return Ok(false);
        };
        Ok(match Self::decode::<StoredClaim>(&entry.value)? {
            claim if claim.is_shared() => self.admits(&ClaimOwner::Shared, service, gear),
            StoredClaim::Stable { owner } | StoredClaim::Pending { owner, .. } => owner == gear,
        })
    }

    /// Gears with a stored registration that advertises `service`. Like
    /// [`live_owner_for_gear`](Self::live_owner_for_gear), this follows durable
    /// lease closure rather than the local cutoff.
    async fn advertisers(&self, service: &str) -> Result<BTreeSet<String>, DirectoryBackendError> {
        Ok(self
            .load_records(false)
            .await?
            .into_iter()
            .filter(|record| record.instance.grpc_services.contains_key(service))
            .map(|record| record.instance.gear.clone())
            .collect())
    }

    /// Whether a live gear outside the publisher list holds the claim of a
    /// scoped `service`.
    async fn has_live_unlisted_holder(
        &self,
        service: &str,
        claim: &StoredClaim,
        grace: Duration,
    ) -> Result<Option<String>, DirectoryBackendError> {
        for holder in claim.holders() {
            if !self.scoped.allows_service(service, holder)
                && self.live_owner_for_gear(service, holder, grace).await?
            {
                return Ok(Some(holder.to_owned()));
            }
        }
        Ok(None)
    }

    /// Put the claim of a scoped `service` into the shared state, so that every
    /// configured publisher can advertise it. There is nothing to roll back: a
    /// shared claim without a live publisher exposes nothing.
    ///
    /// The write is conditional on the claim version read here. A registration
    /// advances that version after publishing its record, so an exclusive owner
    /// that this check did not see either fails the write or fails its own
    /// confirmation.
    async fn share_claim(
        &self,
        service: &str,
        gear: &str,
        grace: Duration,
    ) -> Result<(), DirectoryBackendError> {
        self.scoped.check_service(service, gear)?;
        let key = Self::claim_key(service);
        let value = Self::encode(&StoredClaim::shared())?;
        for _ in 0..MAX_CAS_RETRIES {
            let current = self.get_entry(&key).await?;
            if let Some(entry) = &current {
                let claim = Self::decode::<StoredClaim>(&entry.value)?;
                if claim.is_shared() {
                    return Ok(());
                }
                if let StoredClaim::Pending { owner, .. } = claim {
                    return Err(conflict(service, owner));
                }
                if let Some(holder) = self
                    .has_live_unlisted_holder(service, &claim, grace)
                    .await?
                {
                    return Err(conflict(service, holder));
                }
            }
            if self.replace_claim(&key, current.as_ref(), &value).await? {
                return Ok(());
            }
        }
        Err(unavailable(anyhow::anyhow!(
            "shared claim contention exceeded retry limit for service {service}"
        )))
    }

    /// Write `value` over the claim observed as `current`. Returns `false` when
    /// the claim changed in the meantime.
    async fn replace_claim(
        &self,
        key: &str,
        current: Option<&CacheEntry>,
        value: &[u8],
    ) -> Result<bool, DirectoryBackendError> {
        let written = match current {
            Some(entry) => self
                .cache
                .compare_and_swap(key, entry.version, value, Ttl::Indefinite)
                .await
                .map(|_| true),
            None => self
                .cache
                .put_if_absent(PutRequest {
                    key,
                    value,
                    ttl: Ttl::Indefinite,
                })
                .await
                .map(|entry| entry.is_some()),
        };
        match written {
            Err(cluster_sdk::ClusterError::CasConflict { .. }) => Ok(false),
            result => result.map_err(Self::cache_error),
        }
    }

    async fn live_owner_for_gear(
        &self,
        service: &str,
        gear: &str,
        _grace: Duration,
    ) -> Result<bool, DirectoryBackendError> {
        let prefix = Self::instance_prefix_for_gear(gear);
        for key in self.scan(&prefix).await? {
            let Some(instance_id) = key
                .strip_prefix(&prefix)
                .and_then(|id| Uuid::parse_str(id).ok())
            else {
                continue;
            };
            let Some((stored, lease, entry, _)) = self.load_instance(gear, instance_id).await?
            else {
                continue;
            };
            from_millis(lease.lease_expires_at_ms)?;
            if entry.version == 0 {
                return Err(unavailable(anyhow::anyhow!(
                    "cache returned version zero for lease key {key}"
                )));
            }
            // Claim ownership follows durable lease closure. The local cutoff
            // can hide a route while the lease is still eligible for confirmation.
            if stored.gear == gear && stored.grpc_services.contains_key(service) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn reserve_claim(
        &self,
        service: &str,
        gear: &str,
        grace: Duration,
    ) -> Result<Option<ClaimReservation>, DirectoryBackendError> {
        if self.scoped.is_scoped_service(service) {
            self.share_claim(service, gear, grace).await?;
            return Ok(None);
        }
        let key = Self::claim_key(service);
        for _ in 0..MAX_CAS_RETRIES {
            let current = self.get_entry(&key).await?;
            let previous_owner = match current
                .as_ref()
                .map(|entry| Self::decode::<StoredClaim>(&entry.value))
                .transpose()?
            {
                Some(StoredClaim::Stable { owner }) if owner == gear => return Ok(None),
                Some(StoredClaim::Stable { owner }) if owner.is_empty() => None,
                Some(StoredClaim::Stable { owner }) => {
                    if self.live_owner_for_gear(service, &owner, grace).await? {
                        return Err(conflict(service, owner));
                    }
                    Some(owner)
                }
                // The service is not scoped here, but replicas with another
                // policy shared it. Take it over only from no one. A publisher
                // this scan misses advances the claim version, or finds the
                // claim gone, when it confirms its registration.
                Some(claim) if claim.is_shared() => {
                    let other = self.advertisers(service).await?;
                    if let Some(other) = other.into_iter().find(|other| other != gear) {
                        return Err(conflict(service, other));
                    }
                    None
                }
                Some(StoredClaim::Pending { owner, .. }) => {
                    return Err(conflict(service, owner));
                }
                None => None,
            };
            let pending = StoredClaim::Pending {
                owner: gear.to_owned(),
                previous_owner: previous_owner.clone(),
                token: Uuid::new_v4(),
                started_at_ms: to_millis(SystemTime::now())?,
                shared: false,
            };
            let pending_value = Self::encode(&pending)?;
            let reserved = match current.as_ref() {
                Some(entry) => self
                    .cache
                    .compare_and_swap(&key, entry.version, &pending_value, Ttl::Indefinite)
                    .await
                    .map(Some),
                None => {
                    self.cache
                        .put_if_absent(PutRequest {
                            key: &key,
                            value: &pending_value,
                            ttl: Ttl::Indefinite,
                        })
                        .await
                }
            };
            match reserved {
                Ok(Some(reserved_entry)) => {
                    let reservation = ClaimReservation {
                        key,
                        owner: gear.to_owned(),
                        pending_version: reserved_entry.version,
                        previous_value: current.map_or_else(
                            || Self::encode(&StoredClaim::vacant()),
                            |entry| Ok(entry.value),
                        )?,
                    };
                    if let Some(previous_owner) = previous_owner {
                        let validation = self
                            .live_owner_for_gear(service, &previous_owner, grace)
                            .await
                            .and_then(|live| {
                                if live {
                                    Err(conflict(service, previous_owner))
                                } else {
                                    Ok(())
                                }
                            });
                        if let Err(error) = validation {
                            self.release_claims(std::slice::from_ref(&reservation))
                                .await;
                            return Err(error);
                        }
                    }
                    return Ok(Some(reservation));
                }
                Ok(None) | Err(cluster_sdk::ClusterError::CasConflict { .. }) => {}
                Err(error) => return Err(Self::cache_error(error)),
            }
        }
        Err(unavailable(anyhow::anyhow!(
            "claim reservation contention exceeded retry limit for service {service}"
        )))
    }

    async fn release_claims(&self, reservations: &[ClaimReservation]) {
        for reservation in reservations.iter().rev() {
            if let Err(error) = self
                .cache
                .compare_and_swap(
                    &reservation.key,
                    reservation.pending_version,
                    &reservation.previous_value,
                    Ttl::Indefinite,
                )
                .await
            {
                Self::log_cleanup_error(&reservation.key, &error);
            }
        }
    }

    async fn finalize_claims(
        &self,
        reservations: &[ClaimReservation],
    ) -> Result<(), DirectoryBackendError> {
        for reservation in reservations {
            let stable_value = Self::encode(&StoredClaim::Stable {
                owner: reservation.owner.clone(),
            })?;
            self.cache
                .compare_and_swap(
                    &reservation.key,
                    reservation.pending_version,
                    &stable_value,
                    Ttl::Indefinite,
                )
                .await
                .map_err(Self::cache_error)?;
        }
        Ok(())
    }

    async fn confirm_published_claim(
        &self,
        service: &str,
        gear: &str,
    ) -> Result<u64, DirectoryBackendError> {
        let key = Self::claim_key(service);
        for _ in 0..MAX_CAS_RETRIES {
            let Some(entry) = self.get_entry(&key).await? else {
                return Err(conflict(service, "unknown".to_owned()));
            };
            match Self::decode::<StoredClaim>(&entry.value)? {
                claim if self.admits(&claim.settled_owner(), service, gear) => {}
                claim if claim.is_shared() => {
                    return Err(conflict(service, SHARED_CLAIM_HOLDER.to_owned()));
                }
                StoredClaim::Stable { owner } | StoredClaim::Pending { owner, .. } => {
                    let owner = if owner.is_empty() {
                        "unknown".to_owned()
                    } else {
                        owner
                    };
                    return Err(conflict(service, owner));
                }
            }
            // Advance the claim version after the record is published. A
            // janitor or deregistration that observed no live owner before
            // this registration now holds a stale version.
            match self
                .cache
                .compare_and_swap(&key, entry.version, &entry.value, Ttl::Indefinite)
                .await
            {
                Ok(updated) => return Ok(updated.version),
                Err(cluster_sdk::ClusterError::CasConflict {
                    current: Some(current),
                    ..
                }) if current.version > entry.version && current.value == entry.value => {
                    // This read came after publication. Claim keys are retained,
                    // so another writer advanced exactly this settled claim
                    // after our read and fenced any older cleanup version.
                    return Ok(current.version);
                }
                Err(cluster_sdk::ClusterError::CasConflict { .. }) => {}
                Err(error) => return Err(Self::cache_error(error)),
            }
        }
        Err(unavailable(anyhow::anyhow!(
            "published claim contention exceeded retry limit for {service}"
        )))
    }

    async fn revoke_failed_lease(
        &self,
        id: &InstanceKey,
        registration: StoredLease,
    ) -> Result<bool, DirectoryBackendError> {
        let key = Self::lease_key(&id.0, id.1);
        for _ in 0..MAX_CAS_RETRIES {
            let Some(entry) = self.get_entry(&key).await? else {
                return Ok(true);
            };
            let current: StoredLease = Self::decode(&entry.value)?;
            if (current.owner(), current.registration_revision)
                != (registration.owner(), registration.registration_revision)
            {
                return Ok(false);
            }
            match self.cache.compare_and_delete(&key, &entry.value).await {
                Ok(true) => {
                    self.forget_generation(id, registration.generation).await;
                    return Ok(true);
                }
                Ok(false) | Err(cluster_sdk::ClusterError::CasConflict { .. }) => {}
                Err(error) => return Err(Self::cache_error(error)),
            }
        }
        Err(unavailable(anyhow::anyhow!(
            "could not revoke failed directory registration lease"
        )))
    }

    async fn reconcile_failed_live_registration(
        &self,
        id: &InstanceKey,
        registration: StoredLease,
        grace: Duration,
    ) -> Result<Option<StoredInstance>, DirectoryBackendError> {
        let lease_key = Self::lease_key(&id.0, id.1);
        let instance_key = Self::instance_key(&id.0, id.1);
        for _ in 0..MAX_CAS_RETRIES {
            self.check_deadline_clock()?;
            let Some(entry) = self.get_entry(&lease_key).await? else {
                return Ok(None);
            };
            let lease: StoredLease = Self::decode(&entry.value)?;
            if (lease.owner(), lease.registration_revision)
                != (registration.owner(), registration.registration_revision)
            {
                return Ok(None);
            }
            let Some(metadata) = self.get_entry(&instance_key).await? else {
                return Ok(None);
            };
            let mut stored: StoredInstance = Self::decode(&metadata.value)?;
            if stored.owner() != lease.owner()
                || stored.registration_revision > lease.registration_revision
            {
                return Ok(None);
            }
            if stored.registration_revision == lease.registration_revision {
                return Ok(Some(stored));
            }
            // Fence the previous bytes before repairing the lease. A publication
            // that timed out may still commit. If it wins the CAS, the next read
            // observes its marker and leaves the published registration alone.
            if stored.publication_fence != Some(registration.registration_revision) {
                stored.publication_fence = Some(registration.registration_revision);
                let value = Self::encode(&stored)?;
                match self
                    .cache
                    .compare_and_swap_value(&instance_key, &metadata.value, &value, Ttl::Indefinite)
                    .await
                {
                    Ok(_) => {}
                    Err(cluster_sdk::ClusterError::CasConflict { .. }) => continue,
                    Err(error) => return Err(Self::cache_error(error)),
                }
            }
            let Some(ttl) = remaining_lease_ttl(lease, grace, self.trusted_now()?)? else {
                return Ok(None);
            };
            let reconciled = StoredLease {
                revision: lease
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| unavailable(anyhow::anyhow!("directory revision exhausted")))?,
                registration_revision: stored.registration_revision,
                registration_attempt: None,
                ..lease
            };
            let value = Self::encode(&reconciled)?;
            match self
                .cache
                .compare_and_swap_value_before(
                    &lease_key,
                    &entry.value,
                    &value,
                    ttl,
                    to_millis(lease.cutoff(grace)?)?,
                )
                .await
            {
                Ok(updated) => {
                    self.remember_lease(id.clone(), updated, reconciled, Some(stored))
                        .await;
                    return Ok(None);
                }
                Err(cluster_sdk::ClusterError::CasConflict { .. }) => {}
                Err(error) => return Err(Self::cache_error(error)),
            }
        }
        Err(unavailable(anyhow::anyhow!(
            "could not reconcile failed live directory registration"
        )))
    }

    async fn cleanup_failed_registration(
        &self,
        id: &InstanceKey,
        stored: Option<&StoredInstance>,
        registration: StoredLease,
        options: LeaseWriteOptions,
    ) -> Option<StoredInstance> {
        if !options.preserve_existing {
            self.cleanup_failed_fresh_registration(id, stored, registration)
                .await;
            return None;
        }
        match self
            .reconcile_failed_live_registration(id, registration, options.grace)
            .await
        {
            Ok(published) => published,
            Err(error) => {
                tracing::warn!(%error, "failed to reconcile unsuccessful live directory registration");
                None
            }
        }
    }

    async fn cleanup_failed_fresh_registration(
        &self,
        id: &InstanceKey,
        stored: Option<&StoredInstance>,
        registration: StoredLease,
    ) {
        // Fence the lease first. Cached heartbeats can advance its revision
        // but cannot change the registration marker or recreate a deleted lease.
        match self.revoke_failed_lease(id, registration).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                tracing::warn!(%error, "failed to revoke unsuccessful directory registration lease");
                return;
            }
        }
        if let Some(stored) = stored {
            match Self::encode(stored) {
                Ok(value) => self.remove_instance_metadata(&id.0, id.1, &value).await,
                Err(error) => tracing::warn!(%error, "failed to encode directory metadata cleanup"),
            }
        }
    }

    async fn remove_instance_metadata(&self, gear: &str, instance_id: Uuid, value: &[u8]) {
        let key = Self::instance_key(gear, instance_id);
        if let Err(error) = self.cache.compare_and_delete(&key, value).await {
            Self::log_cleanup_error(&key, &error);
        }
    }

    async fn release_unused_claims(
        &self,
        stored: &StoredInstance,
    ) -> Result<(), DirectoryBackendError> {
        for service in stored.grpc_services.keys() {
            let claim_key = Self::claim_key(service);
            if let Some(entry) = self.get_entry(&claim_key).await?
                && matches!(
                    Self::decode::<StoredClaim>(&entry.value)?,
                    StoredClaim::Stable { owner } if owner == stored.gear
                )
                && !self
                    .live_owner_for_gear(service, &stored.gear, self.grace)
                    .await?
            {
                let empty_claim = Self::encode(&StoredClaim::vacant())?;
                if let Err(error) = self
                    .cache
                    .compare_and_swap(&claim_key, entry.version, &empty_claim, Ttl::Indefinite)
                    .await
                {
                    Self::log_cleanup_error(&claim_key, &error);
                }
            }
        }
        Ok(())
    }

    fn generation_key(instance_id: Uuid) -> String {
        // UUIDs with the same first byte share a sequence. This bounds
        // persistent metadata to 256 keys.
        format!(
            "{GENERATION_SEQUENCE_PREFIX}{:02x}",
            instance_id.as_bytes()[0]
        )
    }

    async fn allocate_generation(&self, key: &str) -> Result<u64, DirectoryBackendError> {
        for _ in 0..MAX_CAS_RETRIES {
            if let Some(entry) = self.get_entry(key).await? {
                let previous = parse_u64(&entry.value)?;
                let next = previous.checked_add(1).ok_or_else(|| {
                    unavailable(anyhow::anyhow!("registration generation exhausted"))
                })?;
                match self
                    .cache
                    .compare_and_swap(
                        key,
                        entry.version,
                        next.to_string().as_bytes(),
                        Ttl::Indefinite,
                    )
                    .await
                {
                    Ok(_) => return Ok(next),
                    Err(cluster_sdk::ClusterError::CasConflict { .. }) => {}
                    Err(error) => return Err(Self::cache_error(error)),
                }
            } else {
                let request = PutRequest {
                    key,
                    value: b"1",
                    ttl: Ttl::Indefinite,
                };
                if self
                    .cache
                    .put_if_absent(request)
                    .await
                    .map_err(Self::cache_error)?
                    .is_some()
                {
                    return Ok(1);
                }
            }
        }
        Err(unavailable(anyhow::anyhow!(
            "generation sequence contention exceeded retry limit"
        )))
    }

    async fn write_fresh_lease(
        &self,
        id: &InstanceKey,
        reported: Option<ReportedState>,
        options: LeaseWriteOptions,
    ) -> Result<(StoredLease, CacheEntry), DirectoryBackendError> {
        let sequence_key = Self::generation_key(id.1);
        let lease_key = Self::lease_key(&id.0, id.1);
        for attempt in 0..MAX_CAS_RETRIES {
            let generation = self.allocate_generation(&sequence_key).await?;
            let provisioned = match self
                .write_lease(&id.0, id.1, generation, reported, options)
                .await
            {
                Err(DirectoryBackendError::FreshLeaseContended) if attempt > 0 => {
                    // An earlier iteration inserted a provisional lease.
                    // Keep the receipt until its resolution can be proved.
                    return Err(unavailable(anyhow::anyhow!(
                        "registration publication is pending"
                    )));
                }
                result => result?,
            };
            // Once this provisional lease is held, no later generation can
            // complete for this ID until the lease is released or expires.
            // A higher allocation seen here could already have completed
            // and deregistered before we acquired the lease.
            let latest = match self.get_entry(&sequence_key).await {
                Ok(Some(entry)) => parse_u64(&entry.value),
                Ok(None) => Err(unavailable(anyhow::anyhow!(
                    "registration generation sequence disappeared"
                ))),
                Err(error) => Err(error),
            };
            if matches!(latest, Ok(current) if current == generation) {
                return Ok(provisioned);
            }
            if let Err(error) = self
                .cache
                .compare_and_delete(&lease_key, &provisioned.1.value)
                .await
            {
                Self::log_cleanup_error(&lease_key, &error);
                return Err(Self::cache_error(error));
            }
            self.forget_generation(id, generation).await;
            latest?;
        }
        Err(unavailable(anyhow::anyhow!(
            "registration generation advanced before lease acquisition"
        )))
    }

    async fn recover_lease_write(
        &self,
        key: &str,
        previous: &CacheEntry,
        attempted: StoredLease,
        grace: Duration,
    ) -> Result<Option<(StoredLease, CacheEntry)>, DirectoryBackendError> {
        for _ in 0..MAX_CAS_RETRIES {
            self.check_deadline_clock()?;
            let Some(current) = self.get_entry(key).await? else {
                return Ok(None);
            };
            let lease: StoredLease = Self::decode(&current.value)?;
            if lease.owner() == attempted.owner()
                && lease.registration_revision == attempted.registration_revision
                && lease.registration_attempt == attempted.registration_attempt
            {
                return Ok(Some((lease, current)));
            }
            if current.value != previous.value {
                return Ok(None);
            }
            let Some(ttl) = remaining_lease_ttl(lease, grace, self.trusted_now()?)? else {
                return Ok(None);
            };
            // The original CAS may still commit. Advancing the old lease's
            // revision fences its exact bytes while retaining its marker.
            let fence = StoredLease {
                revision: attempted.revision,
                ..lease
            };
            match self
                .cache
                .compare_and_swap_value_before(
                    key,
                    &current.value,
                    &Self::encode(&fence)?,
                    ttl,
                    to_millis(lease.cutoff(grace)?)?,
                )
                .await
            {
                Ok(_) => return Ok(None),
                Err(cluster_sdk::ClusterError::CasConflict { .. }) => {}
                Err(error) => return Err(Self::cache_error(error)),
            }
        }
        Err(unavailable(anyhow::anyhow!(
            "could not resolve ambiguous live directory lease write"
        )))
    }

    async fn replace_registration_lease(
        &self,
        request: PutRequest<'_>,
        previous: &CacheEntry,
        lease: StoredLease,
        grace: Duration,
    ) -> Result<Option<(StoredLease, CacheEntry)>, DirectoryBackendError> {
        match self
            .cache
            .compare_and_swap_value_before(
                request.key,
                &previous.value,
                request.value,
                request.ttl,
                to_millis(Self::decode::<StoredLease>(&previous.value)?.cutoff(grace)?)?,
            )
            .await
        {
            Ok(entry) => Ok(Some((lease, entry))),
            Err(cluster_sdk::ClusterError::CasConflict { .. }) => Ok(None),
            Err(error) => {
                if lease.registration_attempt.is_some() {
                    match self
                        .recover_lease_write(request.key, previous, lease, grace)
                        .await
                    {
                        Ok(Some(recovered)) => return Ok(Some(recovered)),
                        Ok(None) => {}
                        Err(recovery_error) => {
                            tracing::warn!(%recovery_error, "failed to resolve directory lease write");
                        }
                    }
                }
                Err(Self::cache_error(error))
            }
        }
    }

    async fn write_lease(
        &self,
        gear: &str,
        instance_id: Uuid,
        generation: u64,
        reported_state: Option<ReportedState>,
        options: LeaseWriteOptions,
    ) -> Result<(StoredLease, CacheEntry), DirectoryBackendError> {
        let key = Self::lease_key(gear, instance_id);
        let registration_attempt = options.preserve_existing.then(Uuid::new_v4);
        for _ in 0..MAX_CAS_RETRIES {
            let current = self.get_entry(&key).await?;
            let now = self.trusted_now()?;
            let expires_at_ms = to_millis(
                now.checked_add(options.ttl)
                    .ok_or_else(|| unavailable(anyhow::anyhow!("lease deadline overflow")))?,
            )?;
            let previous_lease = current
                .as_ref()
                .map(|entry| Self::decode::<StoredLease>(&entry.value))
                .transpose()?;
            if options.preserve_existing {
                let Some(previous) = previous_lease.as_ref() else {
                    return Err(DirectoryBackendError::NotFound);
                };
                if previous.generation != generation
                    || previous.session_id != options.session_id
                    || previous.lease_id != options.lease_id
                {
                    return Err(DirectoryBackendError::LeaseConflict);
                }
                if !previous.is_live(options.grace, now)? {
                    return Err(unavailable(anyhow::anyhow!(
                        "registration closure is pending"
                    )));
                }
            } else if previous_lease.is_some() {
                // Publication is checked at the registration boundary. A
                // competing provisional lease alone cannot fence this session.
                return Err(DirectoryBackendError::FreshLeaseContended);
            }
            let revision = previous_lease
                .as_ref()
                .map_or(0, |lease| lease.revision)
                .checked_add(1)
                .ok_or_else(|| unavailable(anyhow::anyhow!("directory revision exhausted")))?;
            let lease = StoredLease {
                session_id: options.session_id,
                lease_id: options.lease_id,
                generation,
                revision,
                registration_revision: revision,
                registration_attempt,
                lease_expires_at_ms: expires_at_ms,
                reported_state: reported_state
                    .or_else(|| {
                        previous_lease
                            .filter(|previous| previous.generation == generation)
                            .map(|previous| previous.reported_state.into())
                    })
                    .unwrap_or_default()
                    .into(),
            };
            let value = Self::encode(&lease)?;
            let request = PutRequest {
                key: &key,
                value: &value,
                ttl: lease_storage_ttl(options.ttl, options.grace),
            };
            let written = if let Some(entry) = current {
                self.replace_registration_lease(request, &entry, lease, options.grace)
                    .await?
            } else {
                match self.cache.put_if_absent(request).await {
                    Ok(entry) => entry.map(|entry| (lease, entry)),
                    Err(error) => {
                        // The fresh write may have committed even though its
                        // response was lost. Its random lease ID fences this
                        // readback from concurrent writes.
                        match self.get_entry(&key).await {
                            Ok(Some(entry)) if entry.value == value => Some((lease, entry)),
                            _ => return Err(Self::cache_error(error)),
                        }
                    }
                }
            };
            if let Some((lease, entry)) = written {
                self.remember_lease((gear.to_owned(), instance_id), entry.clone(), lease, None)
                    .await;
                return Ok((lease, entry));
            }
        }
        Err(unavailable(anyhow::anyhow!(
            "lease contention exceeded retry limit for {gear}/{instance_id}"
        )))
    }

    async fn reserve_instance_claims(
        &self,
        stored: &StoredInstance,
        reservations: &mut Vec<ClaimReservation>,
        grace: Duration,
    ) -> Result<(), DirectoryBackendError> {
        let keys: HashSet<_> = stored
            .grpc_services
            .keys()
            .map(|service| Self::claim_key(service))
            .collect();
        let mut obsolete = Vec::new();
        reservations.retain(|reservation| {
            if keys.contains(&reservation.key) {
                true
            } else {
                obsolete.push(reservation.clone());
                false
            }
        });
        self.release_claims(&obsolete).await;
        for service in stored.grpc_services.keys() {
            if !reservations
                .iter()
                .any(|reservation| reservation.key == Self::claim_key(service))
                && let Some(reservation) = self.reserve_claim(service, &stored.gear, grace).await?
            {
                reservations.push(reservation);
            }
            if !self
                .claim_matches_registration(service, &stored.gear)
                .await?
            {
                let holder = match self.observe_claim(service).await?.1 {
                    ClaimOwner::Gear(owner) => owner,
                    ClaimOwner::Shared => SHARED_CLAIM_HOLDER.to_owned(),
                    ClaimOwner::Unclaimed => "unknown".to_owned(),
                };
                return Err(conflict(service, holder));
            }
        }
        Ok(())
    }

    async fn write_instance(
        &self,
        incoming: &GearInstance,
        lease: StoredLease,
        reservations: &mut Vec<ClaimReservation>,
        grace: Duration,
    ) -> Result<StoredInstance, DirectoryBackendError> {
        let key = Self::instance_key(&incoming.gear, incoming.instance_id);
        let lease_key = Self::lease_key(&incoming.gear, incoming.instance_id);
        for _ in 0..MAX_CAS_RETRIES {
            let current = self.get_entry(&key).await?;
            let previous = current
                .as_ref()
                .map(|entry| Self::decode::<StoredInstance>(&entry.value))
                .transpose()?;
            if previous.as_ref().is_some_and(|previous| {
                (previous.generation, previous.registration_revision)
                    > (lease.generation, lease.registration_revision)
            }) {
                return Err(unavailable(anyhow::anyhow!(
                    "registration metadata was superseded"
                )));
            }
            let existing = previous
                .filter(|previous| previous.owner() == lease.owner())
                .map(|previous| to_gear_instance(&previous));
            let merged = merge_instance(existing.as_ref(), incoming);
            let mut stored = from_gear_instance(&merged, lease);
            self.reserve_instance_claims(&stored, reservations, grace)
                .await?;
            let current_lease = self
                .get_entry(&lease_key)
                .await?
                .map(|entry| Self::decode::<StoredLease>(&entry.value))
                .transpose()?
                .filter(|current| {
                    current.owner() == lease.owner()
                        && current.registration_revision == lease.registration_revision
                })
                .ok_or_else(|| unavailable(anyhow::anyhow!("registration lease was superseded")))?;
            stored.reported_state = current_lease.reported_state;
            let value = Self::encode(&stored)?;
            let result = if let Some(entry) = current {
                self.cache
                    .compare_and_swap_value(&key, &entry.value, &value, Ttl::Indefinite)
                    .await
                    .map(Some)
            } else {
                self.cache
                    .put_if_absent(PutRequest {
                        key: &key,
                        value: &value,
                        ttl: Ttl::Indefinite,
                    })
                    .await
            };
            match result {
                Ok(Some(_)) => return Ok(stored),
                Ok(None) | Err(cluster_sdk::ClusterError::CasConflict { .. }) => {}
                Err(error) => {
                    // A transport failure can leave a committed publication.
                    // Confirm its exact bytes before finalizing its claims.
                    if matches!(self.get_entry(&key).await, Ok(Some(entry)) if entry.value == value)
                    {
                        return Ok(stored);
                    }
                    return Err(Self::cache_error(error));
                }
            }
        }
        Err(unavailable(anyhow::anyhow!(
            "instance contention exceeded retry limit for {}/{}",
            incoming.gear,
            incoming.instance_id
        )))
    }

    async fn event_record(
        &self,
        gear: &str,
        instance_id: Uuid,
        _grace: Duration,
    ) -> Result<Option<FeedRecord>, DirectoryBackendError> {
        let Some((stored, lease, _, _)) = self.load_instance(gear, instance_id).await? else {
            return Ok(None);
        };
        let expires_at = from_millis(lease.lease_expires_at_ms)?;
        let mut instance = to_gear_instance(&stored);
        let claims = self.filter_services(&mut instance).await?;
        Ok(Some(FeedRecord {
            record: DirectoryRecord {
                instance: Arc::new(instance),
                session_id: lease.session_id,
                lease_id: lease.lease_id,
                generation: lease.generation,
                revision: lease.revision,
                registration_revision: stored.registration_revision,
                lease_expires_at: expires_at,
                claims,
            },
        }))
    }

    async fn filter_services(
        &self,
        instance: &mut GearInstance,
    ) -> Result<Arc<HashMap<String, ServiceClaim>>, DirectoryBackendError> {
        let mut claims = HashMap::new();
        for (service, endpoint) in std::mem::take(&mut instance.grpc_services) {
            let (version, owner) = self.observe_claim(&service).await?;
            let visible = self.admits(&owner, &service, &instance.gear);
            if visible {
                instance
                    .grpc_services
                    .insert(service.clone(), endpoint.clone());
            }
            claims.insert(
                service,
                ServiceClaim {
                    endpoint,
                    version,
                    visible,
                },
            );
        }
        Ok(Arc::new(claims))
    }

    async fn renew_feed_record(
        &self,
        key: &InstanceKey,
        entry: CacheEntry,
        lease: StoredLease,
        known: &mut FeedRecord,
        grace: Duration,
    ) -> Result<Option<DirectoryChange>, DirectoryBackendError> {
        let expires_at = from_millis(lease.lease_expires_at_ms)?;
        if lease.registration_revision == 0
            || lease.registration_revision != known.record.registration_revision
            || lease.owner() != known.record.owner()
            || expires_at
                .checked_add(grace)
                .is_none_or(|visible_until| visible_until <= SystemTime::now())
        {
            return Ok(None);
        }
        self.remember_lease(key.clone(), entry, lease, None).await;
        if lease.revision > known.record.revision {
            let reported: ReportedState = lease.reported_state.into();
            known.record = DirectoryRecord {
                instance: Arc::new(
                    (*known.record.instance)
                        .clone()
                        .with_reported_state(reported),
                ),
                session_id: lease.session_id,
                lease_id: lease.lease_id,
                generation: lease.generation,
                revision: lease.revision,
                registration_revision: lease.registration_revision,
                lease_expires_at: expires_at,
                claims: Arc::clone(&known.record.claims),
            };
        }
        Ok(Some(DirectoryChange::Renew(known.record.clone())))
    }

    async fn apply_cache_event(
        &self,
        event: CacheEvent,
        grace: Duration,
        projected: &mut HashMap<InstanceKey, FeedRecord>,
    ) -> Result<Vec<DirectoryChange>, DirectoryBackendError> {
        let key = event.key();
        if matches!(event, CacheEvent::Changed { .. })
            && let Some(id) = key
                .strip_prefix(LEASE_PREFIX)
                .and_then(parse_record_segments)
            && let Some(known) = projected.get_mut(&id)
            && let Some(entry) = self.get_entry(key).await?
        {
            let lease = Self::decode::<StoredLease>(&entry.value)?;
            if let Some(change) = self
                .renew_feed_record(&id, entry, lease, known, grace)
                .await?
            {
                return Ok(vec![change]);
            }
        }
        self.refresh_feed_records(key, grace, projected).await
    }

    async fn apply_value_event(
        &self,
        key: &str,
        entry: CacheEntry,
        grace: Duration,
        projected: &mut HashMap<InstanceKey, FeedRecord>,
    ) -> Result<Vec<DirectoryChange>, DirectoryBackendError> {
        if let Some(id) = key
            .strip_prefix(LEASE_PREFIX)
            .and_then(parse_record_segments)
            && let Some(known) = projected.get_mut(&id)
        {
            let lease = Self::decode::<StoredLease>(&entry.value)?;
            if lease.generation == known.record.generation && lease.owner() != known.record.owner()
            {
                return self.refresh_feed_records(key, grace, projected).await;
            }
            if (
                lease.generation,
                lease.revision,
                lease.registration_revision,
            ) <= (
                known.record.generation,
                known.record.revision,
                known.record.registration_revision,
            ) {
                return Ok(Vec::new());
            }
            if let Some(change) = self
                .renew_feed_record(&id, entry, lease, known, grace)
                .await?
            {
                return Ok(vec![change]);
            }
        }
        self.refresh_feed_records(key, grace, projected).await
    }

    async fn refresh_feed_records(
        &self,
        key: &str,
        grace: Duration,
        projected: &mut HashMap<InstanceKey, FeedRecord>,
    ) -> Result<Vec<DirectoryChange>, DirectoryBackendError> {
        if let Some(id) = parse_record_key(key) {
            let known_generation = self
                .registrations
                .lock()
                .await
                .get(&id)
                .and_then(|cached| cached.instance.as_ref())
                .map(|stored| stored.generation);
            if let Some(record) = self.event_record(&id.0, id.1, grace).await? {
                let change = DirectoryChange::Upsert(record.record.clone());
                projected.insert(id, record);
                return Ok(vec![change]);
            }
            if let Some(entry) = self.get_entry(&Self::lease_key(&id.0, id.1)).await? {
                let lease = Self::decode::<StoredLease>(&entry.value)?;
                if projected
                    .get(&id)
                    .is_some_and(|known| known.record.owner() == lease.owner())
                {
                    return Ok(Vec::new());
                }
            }
            // Tombstone only a generation observed before fetching the record.
            // A lease written before its successor instance is still incomplete.
            let previous = projected.remove(&id).map(|known| known.record.generation);
            let removed_generation = previous.max(known_generation);
            if let Some(generation) = removed_generation {
                self.forget_generation(&id, generation).await;
            }
            return Ok(removed_generation.map_or_else(Vec::new, |generation| {
                let (gear, instance_id) = id;
                vec![DirectoryChange::Remove {
                    gear,
                    instance_id,
                    generation,
                }]
            }));
        }
        if let Some(service) = key
            .strip_prefix(CLAIM_PREFIX)
            .and_then(unhex)
            .and_then(|bytes| String::from_utf8(bytes).ok())
        {
            let (version, owner) = self.observe_claim(&service).await?;
            return Ok(vec![DirectoryChange::Claim {
                service,
                version,
                owner,
            }]);
        }
        Ok(Vec::new())
    }

    async fn feed_projection(&self) -> HashMap<InstanceKey, FeedRecord> {
        self.snapshot
            .lock()
            .await
            .iter()
            .map(|record| {
                let key = (record.instance.gear.clone(), record.instance.instance_id);
                (
                    key,
                    FeedRecord {
                        record: record.clone(),
                    },
                )
            })
            .collect()
    }

    async fn apply_watch_event(
        &self,
        event: CacheWatchEvent,
        projected: &mut HashMap<InstanceKey, FeedRecord>,
    ) -> Result<Vec<DirectoryChange>, DirectoryBackendError> {
        match event {
            CacheWatchEvent::Event(event) => {
                self.apply_cache_event(event, self.grace, projected).await
            }
            CacheWatchEvent::ChangedWithValue { key, entry } => {
                self.apply_value_event(&key, entry, self.grace, projected)
                    .await
            }
            CacheWatchEvent::Lagged { dropped } => Err(unavailable(anyhow::anyhow!(
                "directory cache watch lagged by {dropped} events"
            ))),
            CacheWatchEvent::Reset => {
                Err(unavailable(anyhow::anyhow!("directory cache watch reset")))
            }
            CacheWatchEvent::Closed(error) => Err(unavailable(anyhow::Error::new(error))),
            _ => Err(unavailable(anyhow::anyhow!(
                "unsupported directory cache watch event"
            ))),
        }
    }

    async fn close_expired_lease(
        &self,
        key: &str,
        entry: &CacheEntry,
        lease: StoredLease,
        grace: Duration,
        now: SystemTime,
    ) -> Result<bool, DirectoryBackendError> {
        // Callers sample the clock before this check, so a step between
        // sampling and validation cannot trigger premature deletion.
        self.check_deadline_clock()?;
        if !lease.can_close(grace, now)? {
            return Ok(false);
        }
        self.cache
            .compare_and_delete(key, &entry.value)
            .await
            .map_err(Self::cache_error)
    }

    async fn janitor(&self, grace: Duration) -> Result<(), DirectoryBackendError> {
        let now = self.trusted_now()?;
        self.prune_cached_leases(grace, now).await;
        self.janitor_lease_keys(grace).await?;
        self.janitor_instance_keys().await?;
        let live_records = self.load_records(false).await?;
        self.janitor_claims(&live_records, grace, now).await?;
        self.restore_missing_claims(&live_records).await
    }

    async fn janitor_instance_keys(&self) -> Result<(), DirectoryBackendError> {
        for key in self.scan(INSTANCE_PREFIX).await? {
            let Some((gear, instance_id)) = parse_instance_key(&key) else {
                continue;
            };
            let Some(instance_entry) = self.get_entry(&key).await? else {
                continue;
            };
            let lease_key = Self::lease_key(&gear, instance_id);
            if self.get_entry(&lease_key).await?.is_none() {
                match self
                    .cache
                    .compare_and_delete(&key, &instance_entry.value)
                    .await
                {
                    Ok(true) => {
                        let stored = Self::decode::<StoredInstance>(&instance_entry.value)?;
                        self.forget_generation(&(gear, instance_id), stored.generation)
                            .await;
                    }
                    Ok(false) => {}
                    Err(error) => Self::log_cleanup_error(&key, &error),
                }
            }
        }
        Ok(())
    }

    async fn janitor_lease_keys(&self, grace: Duration) -> Result<(), DirectoryBackendError> {
        for key in self.scan(LEASE_PREFIX).await? {
            if let Some(entry) = self.get_entry(&key).await? {
                let lease = Self::decode::<StoredLease>(&entry.value)?;
                self.close_expired_lease(&key, &entry, lease, grace, SystemTime::now())
                    .await?;
            }
        }
        Ok(())
    }

    async fn janitor_claims(
        &self,
        live_records: &[DirectoryRecord],
        grace: Duration,
        now: SystemTime,
    ) -> Result<(), DirectoryBackendError> {
        for key in self.scan(CLAIM_PREFIX).await? {
            let Some(service) = key
                .strip_prefix(CLAIM_PREFIX)
                .and_then(unhex)
                .and_then(|bytes| String::from_utf8(bytes).ok())
            else {
                continue;
            };
            let Some(entry) = self.get_entry(&key).await? else {
                continue;
            };
            let current = Self::decode::<StoredClaim>(&entry.value)?;
            if current.is_shared() || self.scoped.is_scoped_service(&service) {
                if let Some(target) = self
                    .scoped_claim_target(&service, &current, live_records, grace, now)
                    .await?
                    && let Err(error) = self
                        .replace_claim(&key, Some(&entry), &Self::encode(&target)?)
                        .await
                {
                    tracing::warn!(%key, %error, "failed to reconcile scoped service claim");
                }
                continue;
            }
            // The owner of an already-stable claim, captured before
            // `claim_reconciliation_target` consumes `current`.
            let stable_owner = match &current {
                StoredClaim::Stable { owner } if !owner.is_empty() => Some(owner.clone()),
                _ => None,
            };
            if let Some(owner) = claim_reconciliation_target(current, &service, live_records, now)?
            {
                // `live_records` is a snapshot taken before this scan, so a
                // registration that finalized its claim after the snapshot makes
                // the owner look absent here. Re-verify the current owner's
                // liveness against a fresh read before clearing or reassigning
                // its claim, so a stale snapshot cannot strip a live gear's
                // service name.
                if let Some(stable_owner) = &stable_owner
                    && self
                        .live_owner_for_gear(&service, stable_owner, grace)
                        .await?
                {
                    continue;
                }
                let value = Self::encode(&StoredClaim::Stable { owner })?;
                if let Err(error) = self
                    .cache
                    .compare_and_swap(&key, entry.version, &value, Ttl::Indefinite)
                    .await
                {
                    Self::log_cleanup_error(&key, &error);
                }
            }
        }
        Ok(())
    }

    /// The state the janitor should give the claim of a service that is scoped
    /// here or is already shared, or `None` to leave it as it is.
    async fn scoped_claim_target(
        &self,
        service: &str,
        claim: &StoredClaim,
        live_records: &[DirectoryRecord],
        grace: Duration,
        now: SystemTime,
    ) -> Result<Option<StoredClaim>, DirectoryBackendError> {
        if claim.is_shared() {
            if self.scoped.is_scoped_service(service) {
                return Ok(None);
            }
            // The service is no longer scoped here. Return it to exclusive
            // ownership once at most one gear advertises it. This scan follows
            // the claim read, so a later publisher fails the versioned write.
            let mut advertisers = self.advertisers(service).await?;
            return Ok(match advertisers.len() {
                0 => Some(StoredClaim::vacant()),
                1 => advertisers
                    .pop_first()
                    .map(|owner| StoredClaim::Stable { owner }),
                _ => None,
            });
        }
        if let StoredClaim::Pending { started_at_ms, .. } = claim
            && !reservation_expired(*started_at_ms, now)?
        {
            return Ok(None);
        }
        if self
            .has_live_unlisted_holder(service, claim, grace)
            .await?
            .is_some()
        {
            return Ok(None);
        }
        // Share the claim even without a live publisher. Sharing exposes
        // nothing by itself, and `live_records` can predate a registration.
        let published = live_records.iter().any(|record| {
            record.instance.grpc_services.contains_key(service)
                && self.scoped.allows_service(service, &record.instance.gear)
        });
        Ok((published || claim.holders().next().is_some()).then(StoredClaim::shared))
    }

    async fn restore_missing_claims(
        &self,
        live_records: &[DirectoryRecord],
    ) -> Result<(), DirectoryBackendError> {
        for record in live_records {
            for service in record.instance.grpc_services.keys() {
                let key = Self::claim_key(service);
                let gear = &record.instance.gear;
                let restored = if !self.scoped.is_scoped_service(service) {
                    StoredClaim::Stable {
                        owner: gear.clone(),
                    }
                } else if self.scoped.allows_service(service, gear) {
                    StoredClaim::shared()
                } else {
                    continue;
                };
                let value = Self::encode(&restored)?;
                match self.get_entry(&key).await? {
                    Some(entry) => {
                        if let StoredClaim::Stable { owner } =
                            Self::decode::<StoredClaim>(&entry.value)?
                            && owner.is_empty()
                            && let Err(error) = self
                                .cache
                                .compare_and_swap(&key, entry.version, &value, Ttl::Indefinite)
                                .await
                        {
                            Self::log_cleanup_error(&key, &error);
                        }
                    }
                    None => {
                        self.cache
                            .put_if_absent(PutRequest {
                                key: &key,
                                value: &value,
                                ttl: Ttl::Indefinite,
                            })
                            .await
                            .map_err(Self::cache_error)?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Whether a claim reservation is old enough for the janitor to resolve it.
fn reservation_expired(started_at_ms: u64, now: SystemTime) -> Result<bool, DirectoryBackendError> {
    Ok(from_millis(started_at_ms)?
        .checked_add(CLAIM_RESERVATION_TTL)
        .is_some_and(|expires| expires <= now))
}

fn claim_reconciliation_target(
    claim: StoredClaim,
    service: &str,
    live_records: &[DirectoryRecord],
    now: SystemTime,
) -> Result<Option<String>, DirectoryBackendError> {
    let has_owner = |owner: &str| {
        live_records.iter().any(|record| {
            record.instance.gear == owner && record.instance.grpc_services.contains_key(service)
        })
    };
    match claim {
        StoredClaim::Pending {
            owner,
            previous_owner,
            started_at_ms,
            ..
        } => {
            if !reservation_expired(started_at_ms, now)? {
                return Ok(None);
            }
            let owner = if has_owner(&owner) {
                owner
            } else if let Some(previous_owner) = previous_owner
                && has_owner(&previous_owner)
            {
                previous_owner
            } else {
                String::new()
            };
            Ok(Some(owner))
        }
        StoredClaim::Stable { owner } => {
            if !owner.is_empty() && has_owner(&owner) {
                return Ok(None);
            }
            let target = live_records
                .iter()
                .find(|record| record.instance.grpc_services.contains_key(service))
                .map_or_else(String::new, |record| record.instance.gear.clone());
            Ok((target != owner).then_some(target))
        }
    }
}

impl CacheDirectoryBackend {
    async fn find_live_registration(
        &self,
        key: &InstanceKey,
        lease_key: &str,
        session_key: &str,
        request: RegistrationRequest,
        grace: Duration,
    ) -> Result<Option<StoredLease>, DirectoryBackendError> {
        for _ in 0..MAX_CAS_RETRIES {
            let Some(entry) = self.get_entry(lease_key).await? else {
                return Ok(None);
            };
            let lease = Self::decode::<StoredLease>(&entry.value)?;
            if lease.is_live(grace, self.trusted_now()?)? {
                return Ok(Some(lease));
            }
            if request.lease.is_some() {
                request.check_live(lease.owner())?;
            } else if request.session_id != lease.session_id {
                if let Err(error) =
                    registration_session_expires_at(request.session_id, self.trusted_now()?)
                {
                    if error.is::<DirectoryExpiredRegistrationSession>() {
                        self.check_live_registration_owner(key, request, lease)
                            .await?;
                    }
                    return Err(session_validation_error(error));
                }
                if self.get_entry(session_key).await?.is_some() {
                    self.check_live_registration_owner(key, request, lease)
                        .await?;
                }
            }
            if self
                .close_expired_lease(lease_key, &entry, lease, grace, SystemTime::now())
                .await?
            {
                self.forget_generation(key, lease.generation).await;
                return Ok(None);
            }
            if !lease.can_close(grace, self.trusted_now()?)? {
                self.check_live_registration_owner(key, request, lease)
                    .await?;
                return Err(unavailable(anyhow::anyhow!(
                    "registration closure is pending"
                )));
            }
        }
        Err(unavailable(anyhow::anyhow!(
            "registration closure contention exceeded retry limit"
        )))
    }

    async fn resolve_receipt(
        &self,
        key: &InstanceKey,
        session_key: &str,
        request: RegistrationRequest,
        grace: Duration,
    ) -> Result<DirectoryRecord, DirectoryBackendError> {
        let lease_key = Self::lease_key(&key.0, key.1);
        for _ in 0..MAX_CAS_RETRIES {
            let Some(entry) = self.get_entry(session_key).await? else {
                // Receipt expiration can coincide with a successful create.
                // Always recheck the lease before reporting confirmed absence.
                return match self
                    .find_live_registration(key, &lease_key, session_key, request, grace)
                    .await?
                {
                    Some(_) => self.replay_registration(key, request, grace).await,
                    None => Err(DirectoryBackendError::NotFound),
                };
            };
            let receipt = SessionReceipt::decode(&entry.value)?;
            if self
                .find_live_registration(key, &lease_key, session_key, request, grace)
                .await?
                .is_some()
            {
                return self.replay_registration(key, request, grace).await;
            }
            let SessionReceipt::Pending {
                deadline_ms,
                retain_until_ms,
                ..
            } = receipt
            else {
                return Err(DirectoryBackendError::NotFound);
            };
            let now = self.trusted_now()?;
            let cutoff = from_millis(deadline_ms)?;
            if now
                .checked_sub(CLOSURE_CLOCK_MARGIN)
                .is_none_or(|earliest| earliest < cutoff)
            {
                return Err(unavailable(anyhow::anyhow!(
                    "registration session is pending"
                )));
            }
            // The writer must change these same receipt bytes to Acquired
            // before publishing metadata. Winning this CAS prevents a paused
            // writer from publishing after the retry reports absence.
            let value = Self::encode(&SessionReceipt::Abandoned)?;
            let ttl = Ttl::Of(
                from_millis(retain_until_ms)?
                    .duration_since(now)
                    .unwrap_or(CLOSURE_CLOCK_MARGIN),
            );
            match self
                .cache
                .compare_and_swap_value(session_key, &entry.value, &value, ttl)
                .await
            {
                Ok(_) => return Err(DirectoryBackendError::NotFound),
                Err(cluster_sdk::ClusterError::CasConflict { .. }) => {}
                Err(error) => return Err(Self::cache_error(error)),
            }
        }
        Err(unavailable(anyhow::anyhow!(
            "registration receipt contention exceeded retry limit"
        )))
    }

    async fn check_live_registration_owner(
        &self,
        key: &InstanceKey,
        request: RegistrationRequest,
        lease: StoredLease,
    ) -> Result<(), DirectoryBackendError> {
        if let Err(conflict) = request.check_live(lease.owner()) {
            if self
                .load_instance(&key.0, key.1)
                .await?
                .is_none_or(|(_, current, _, _)| current.owner() != lease.owner())
            {
                return Err(unavailable(anyhow::anyhow!(
                    "registration publication is pending"
                )));
            }
            return Err(conflict);
        }
        Ok(())
    }

    async fn release_unwritten_session(
        &self,
        pending: Option<&PendingSession>,
        error: &DirectoryBackendError,
    ) -> Result<(), DirectoryBackendError> {
        if matches!(error, DirectoryBackendError::FreshLeaseContended)
            && let Some(pending) = pending
        {
            // No lease was written for this attempt. Only its exact receipt
            // may be removed, so a newer retry remains fenced.
            self.cache
                .compare_and_delete(&pending.key, &pending.value)
                .await
                .map_err(Self::cache_error)?;
        }
        Ok(())
    }

    async fn acquire_session(&self, pending: &PendingSession) -> Result<(), DirectoryBackendError> {
        self.check_deadline_clock()?;
        self.cache
            .compare_and_swap_value_before(
                &pending.key,
                &pending.value,
                &Self::encode(&SessionReceipt::Acquired)?,
                pending.ttl(),
                pending.deadline_ms,
            )
            .await
            .map_err(Self::cache_error)?;
        Ok(())
    }

    async fn replay_registration(
        &self,
        key: &InstanceKey,
        request: RegistrationRequest,
        grace: Duration,
    ) -> Result<DirectoryRecord, DirectoryBackendError> {
        let Some((mut stored, published, _, _)) = self.load_instance(&key.0, key.1).await? else {
            return Err(unavailable(anyhow::anyhow!(
                "registration publication is pending"
            )));
        };
        request.check_live(published.owner())?;
        if !published.is_live(grace, self.trusted_now()?)? {
            return Err(unavailable(anyhow::anyhow!(
                "registration closure is pending"
            )));
        }
        if stored.registration_revision != published.registration_revision {
            return Err(unavailable(anyhow::anyhow!(
                "registration publication is pending"
            )));
        }
        let mut instance = to_gear_instance(&stored);
        let expected_services = instance.grpc_services.len();
        let claims = self.filter_services(&mut instance).await?;
        if instance.grpc_services.len() != expected_services {
            return Err(unavailable(anyhow::anyhow!(
                "registration claim publication is pending"
            )));
        }
        stored.reported_state = published.reported_state;
        Ok(DirectoryRecord {
            instance: Arc::new(to_gear_instance(&stored)),
            session_id: published.session_id,
            lease_id: published.lease_id,
            generation: published.generation,
            revision: published.revision,
            registration_revision: published.registration_revision,
            lease_expires_at: from_millis(published.lease_expires_at_ms)?,
            claims,
        })
    }
}

#[async_trait]
impl DirectoryBackend for CacheDirectoryBackend {
    fn deadline_clock_trusted(&self) -> bool {
        self.cache.deadline_clock_trusted()
    }

    async fn register(
        &self,
        instance: Arc<GearInstance>,
        request: RegistrationRequest,
        ttl: Duration,
        grace: Duration,
    ) -> Result<DirectoryRecord, DirectoryBackendError> {
        self.check_deadline_clock()?;
        let key = (instance.gear.clone(), instance.instance_id);
        let lease_key = Self::lease_key(&key.0, key.1);
        let session_key = format!("{SESSION_PREFIX}{lease_key}/{}", request.session_id);
        let current = self
            .find_live_registration(&key, &lease_key, &session_key, request, grace)
            .await?;
        let live_existing = match current {
            Some(lease) => {
                self.check_live_registration_owner(&key, request, lease)
                    .await?;
                if request.lease.is_none() {
                    return self.replay_registration(&key, request, grace).await;
                }
                Some(lease)
            }
            _ if request.lease.is_some() => return Err(DirectoryBackendError::NotFound),
            _ => None,
        };

        let pending = if live_existing.is_none() {
            if self.get_entry(&session_key).await?.is_some() {
                return self
                    .resolve_receipt(&key, &session_key, request, grace)
                    .await;
            }
            let now = self.trusted_now()?;
            let retention_until = match registration_session_expires_at(request.session_id, now) {
                Ok(deadline) => deadline,
                Err(error) if error.is::<DirectoryExpiredRegistrationSession>() => {
                    // A concurrent request with this session could publish
                    // between the initial lease lookup and the age check.
                    return self
                        .resolve_receipt(&key, &session_key, request, grace)
                        .await;
                }
                Err(error) => return Err(session_validation_error(error)),
            };
            let deadline_ms = to_millis((now + CLAIM_RESERVATION_TTL).min(retention_until))?;
            Some(PendingSession {
                key: session_key,
                value: Self::encode(&SessionReceipt::Pending {
                    attempt_id: Uuid::new_v4(),
                    deadline_ms,
                    retain_until_ms: to_millis(retention_until)?,
                })?,
                deadline_ms,
                retention_until,
            })
        } else {
            None
        };
        let mut reservations = Vec::new();
        for service in instance.grpc_services.keys() {
            match self.reserve_claim(service, &instance.gear, grace).await {
                Ok(Some(reservation)) => reservations.push(reservation),
                Ok(None) => {}
                Err(error) => {
                    self.release_claims(&reservations).await;
                    return Err(error);
                }
            }
        }

        if let Some(pending) = &pending {
            let session = self
                .cache
                .put_if_absent(PutRequest {
                    key: &pending.key,
                    value: &pending.value,
                    ttl: pending.ttl(),
                })
                .await;
            match session {
                Ok(Some(_)) => {}
                Ok(None) => {
                    self.release_claims(&reservations).await;
                    return self
                        .resolve_receipt(&key, &pending.key, request, grace)
                        .await;
                }
                Err(error) => {
                    self.release_claims(&reservations).await;
                    return Err(Self::cache_error(error));
                }
            }
        }

        let options = LeaseWriteOptions {
            session_id: request.session_id,
            lease_id: live_existing.map_or_else(Uuid::new_v4, |lease| lease.lease_id),
            preserve_existing: live_existing.is_some(),
            ttl,
            grace,
        };
        let lease = match live_existing {
            Some(lease) => {
                self.write_lease(
                    &key.0,
                    key.1,
                    lease.generation,
                    instance.reported_state,
                    options,
                )
                .await
            }
            None => {
                self.write_fresh_lease(&key, instance.reported_state, options)
                    .await
            }
        };
        let (registration, _) = match lease {
            Ok(result) => result,
            Err(error) => {
                self.release_claims(&reservations).await;
                self.release_unwritten_session(pending.as_ref(), &error)
                    .await?;
                return Err(error);
            }
        };

        if let Some(pending) = &pending
            && let Err(error) = self.acquire_session(pending).await
        {
            // The provisional lease alone cannot publish metadata. Abandon
            // it before returning an uncertain acquisition to the caller.
            self.cleanup_failed_fresh_registration(&key, None, registration)
                .await;
            self.release_claims(&reservations).await;
            return Err(error);
        }

        let mut stored = match self
            .write_instance(&instance, registration, &mut reservations, grace)
            .await
        {
            Ok(stored) => stored,
            Err(error) => {
                let Some(published) = self
                    .cleanup_failed_registration(&key, None, registration, options)
                    .await
                else {
                    self.release_claims(&reservations).await;
                    return Err(error);
                };
                published
            }
        };
        let confirmation = async {
            self.check_deadline_clock()?;
            self.finalize_claims(&reservations).await?;
            let mut claims = HashMap::new();
            for (service, endpoint) in &stored.grpc_services {
                let version = self
                    .confirm_published_claim(service, &instance.gear)
                    .await?;
                claims.insert(
                    service.clone(),
                    ServiceClaim {
                        endpoint: Endpoint::from_uri(endpoint.clone()),
                        version,
                        visible: true,
                    },
                );
            }
            let entry = self
                .get_entry(&Self::lease_key(&key.0, key.1))
                .await?
                .ok_or_else(|| {
                    unavailable(anyhow::anyhow!(
                        "registration lease disappeared before confirmation"
                    ))
                })?;
            let lease = Self::decode::<StoredLease>(&entry.value)?;
            if (lease.owner(), lease.registration_revision)
                != (registration.owner(), registration.registration_revision)
            {
                return Err(unavailable(anyhow::anyhow!(
                    "registration was superseded before confirmation"
                )));
            }
            Ok((entry, lease, claims))
        }
        .await;
        let (current_lease_entry, lease, claims) = match confirmation {
            Ok(result) => result,
            Err(error) => {
                let _ = self
                    .cleanup_failed_registration(&key, Some(&stored), registration, options)
                    .await;
                self.release_claims(&reservations).await;
                return Err(error);
            }
        };
        // Reflect any heartbeat that landed between the instance write and this
        // final lease read, so the returned record's reported state matches the
        // lease revision it carries (mirrors `load_instance`).
        stored.reported_state = lease.reported_state;
        self.remember_lease(key, current_lease_entry, lease, Some(stored.clone()))
            .await;
        Ok(DirectoryRecord {
            instance: Arc::new(to_gear_instance(&stored)),
            session_id: lease.session_id,
            lease_id: lease.lease_id,
            generation: lease.generation,
            revision: lease.revision,
            registration_revision: lease.registration_revision,
            lease_expires_at: from_millis(lease.lease_expires_at_ms)?,
            claims: Arc::new(claims),
        })
    }

    async fn heartbeat(
        &self,
        gear: &str,
        instance_id: Uuid,
        owner: RegistrationLease,
        reported: ReportedState,
        ttl: Duration,
        grace: Duration,
    ) -> Result<Option<DirectoryRecord>, DirectoryBackendError> {
        self.check_deadline_clock()?;
        let key = (gear.to_owned(), instance_id);
        let lease_key = Self::lease_key(gear, instance_id);
        let registration = if let Some(cached) = self.cached_registration(&key).await {
            Some(cached)
        } else {
            self.load_instance(gear, instance_id).await?;
            self.cached_registration(&key).await
        };
        let (mut stored, mut cached) =
            registration.map_or((None, None), |(stored, entry)| (Some(stored), Some(entry)));
        for _ in 0..MAX_CAS_RETRIES {
            let (entry, from_cache) = match cached.take() {
                Some(entry) => (entry, true),
                None => match self.get_entry(&lease_key).await? {
                    Some(entry) => (entry, false),
                    None => return Ok(None),
                },
            };
            let lease: StoredLease = Self::decode(&entry.value)?;
            let now = self.trusted_now()?;
            let cutoff = lease.cutoff(grace)?;
            if from_cache && (lease.owner() != owner || now >= cutoff) {
                continue;
            }
            if lease.owner() != owner {
                return Err(DirectoryBackendError::LeaseConflict);
            }
            if now >= cutoff {
                if self
                    .close_expired_lease(&lease_key, &entry, lease, grace, now)
                    .await?
                {
                    self.forget_generation(&key, lease.generation).await;
                    return Ok(None);
                }
                if !lease.can_close(grace, self.trusted_now()?)? {
                    return Err(unavailable(anyhow::anyhow!(
                        "registration closure is pending"
                    )));
                }
                continue;
            }
            if stored
                .as_ref()
                .is_none_or(|record| record.owner() != lease.owner())
            {
                stored = self
                    .load_instance(gear, instance_id)
                    .await?
                    .map(|(stored, _, _, _)| stored);
            }
            let Some(metadata) = stored
                .as_ref()
                .filter(|record| record.owner() == lease.owner())
            else {
                return Err(unavailable(anyhow::anyhow!(
                    "registration publication is pending"
                )));
            };
            let next_expires = now
                .checked_add(ttl)
                .ok_or_else(|| unavailable(anyhow::anyhow!("lease deadline overflow")))?;
            let next = StoredLease {
                revision: lease
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| unavailable(anyhow::anyhow!("directory revision exhausted")))?,
                lease_expires_at_ms: to_millis(next_expires)?,
                reported_state: reported.into(),
                ..lease
            };
            let value = Self::encode(&next)?;
            let lease_expires_at = from_millis(next.lease_expires_at_ms)?;
            match self
                .cache
                .compare_and_swap_value_before(
                    &lease_key,
                    &entry.value,
                    &value,
                    lease_storage_ttl(ttl, grace),
                    to_millis(cutoff)?,
                )
                .await
            {
                Ok(updated) => {
                    self.check_deadline_clock()?;
                    self.remember_lease(key, updated, next, None).await;
                    let instance = to_gear_instance(metadata).with_reported_state(reported);
                    let record = DirectoryRecord {
                        instance: Arc::new(instance),
                        session_id: next.session_id,
                        lease_id: next.lease_id,
                        generation: next.generation,
                        revision: next.revision,
                        registration_revision: next.registration_revision,
                        lease_expires_at,
                        claims: Arc::default(),
                    };
                    return Ok(Some(record));
                }
                Err(cluster_sdk::ClusterError::CasConflict { .. }) => {
                    let Some(current) = self.get_entry(&lease_key).await? else {
                        return Ok(None);
                    };
                    if current.value == entry.value && self.trusted_now()? < cutoff {
                        return Err(unavailable(anyhow::anyhow!(
                            "lease renewal acceptance is unresolved"
                        )));
                    }
                    cached = Some(current);
                }
                Err(error) => return Err(Self::cache_error(error)),
            }
        }
        Err(unavailable(anyhow::anyhow!(
            "heartbeat contention exceeded retry limit for {gear}/{instance_id}"
        )))
    }

    async fn recover_renewal(
        &self,
        record: DirectoryRecord,
    ) -> Result<Option<DirectoryRecord>, DirectoryBackendError> {
        Ok(self
            .event_record(
                &record.instance.gear,
                record.instance.instance_id,
                self.grace,
            )
            .await?
            .filter(|current| current.record.owner() == record.owner())
            .map(|current| current.record))
    }

    async fn deregister(
        &self,
        gear: &str,
        instance_id: Uuid,
        owner: RegistrationLease,
    ) -> Result<Option<DirectoryRecord>, DirectoryBackendError> {
        let lease_key = Self::lease_key(gear, instance_id);
        for _ in 0..MAX_CAS_RETRIES {
            let Some((stored, lease, lease_entry, instance_value)) =
                self.load_instance(gear, instance_id).await?
            else {
                let Some(entry) = self.get_entry(&lease_key).await? else {
                    return Ok(None);
                };
                if Self::decode::<StoredLease>(&entry.value)?.owner() != owner {
                    return Err(DirectoryBackendError::LeaseConflict);
                }
                return Err(unavailable(anyhow::anyhow!(
                    "registration publication is pending"
                )));
            };
            if lease.owner() != owner {
                return Err(DirectoryBackendError::LeaseConflict);
            }
            let record = DirectoryRecord {
                instance: Arc::new(to_gear_instance(&stored)),
                session_id: lease.session_id,
                lease_id: lease.lease_id,
                generation: lease.generation,
                revision: lease.revision,
                registration_revision: stored.registration_revision,
                lease_expires_at: from_millis(lease.lease_expires_at_ms)?,
                claims: Arc::default(),
            };
            if !self
                .cache
                .compare_and_delete(&lease_key, &lease_entry.value)
                .await
                .map_err(Self::cache_error)?
            {
                continue;
            }
            self.forget_generation(&(gear.to_owned(), instance_id), stored.generation)
                .await;
            self.remove_instance_metadata(gear, instance_id, &instance_value)
                .await;
            if let Err(error) = self.release_unused_claims(&stored).await {
                tracing::warn!(%error, %gear, %instance_id, "claim cleanup after directory deregistration failed");
            }
            return Ok(Some(record));
        }
        Err(unavailable(anyhow::anyhow!(
            "deregister contention exceeded retry limit for {gear}/{instance_id}"
        )))
    }

    async fn load_all(
        &self,
        _grace: Duration,
    ) -> Result<Vec<DirectoryRecord>, DirectoryBackendError> {
        let records = self.load_records(true).await?;
        *self.snapshot.lock().await = records.clone();
        Ok(records)
    }

    async fn janitor(&self, grace: Duration) -> Result<(), DirectoryBackendError> {
        CacheDirectoryBackend::janitor(self, grace).await
    }

    #[cfg(test)]
    async fn test_owner(&self, gear: &str, id: Uuid, grace: Duration) -> Option<RegistrationLease> {
        let key = (gear.to_owned(), id);
        let cached = self
            .registrations
            .lock()
            .await
            .get(&key)
            .map(|registration| registration.lease);
        let lease = if let Some(cached) = cached {
            cached
        } else {
            let entry = self.get_entry(&Self::lease_key(gear, id)).await.ok()??;
            Self::decode::<StoredLease>(&entry.value).ok()?
        };
        lease
            .is_live(grace, SystemTime::now())
            .ok()?
            .then(|| lease.owner())
    }

    async fn changes(&self) -> Result<DirectoryChangeStream, DirectoryBackendError> {
        let watch = if self.cache.features().prefix_watch() {
            match self
                .cache
                .watch_prefix_with_values(PREFIX, LEASE_PREFIX)
                .await
            {
                Err(cluster_sdk::ClusterError::Unsupported { .. }) => self
                    .cache
                    .watch_prefix(PREFIX)
                    .await
                    .map_err(Self::cache_error)?,
                result => result.map_err(Self::cache_error)?,
            }
        } else {
            PollingPrefixWatch::spawn_with_values(
                Arc::clone(&self.cache),
                PREFIX,
                LEASE_PREFIX,
                PREFIX_POLL_INTERVAL,
            )
        };
        let stream = stream::unfold(
            (watch, self.clone(), None, Vec::<DirectoryChange>::new()),
            |(mut watch, backend, projected, mut pending)| async move {
                // The gear subscribes before loading the snapshot, then polls
                // the stream. Its first renewal can use the completed snapshot.
                let mut projected = match projected {
                    Some(projected) => projected,
                    None => backend.feed_projection().await,
                };
                loop {
                    if let Some(change) = pending.pop() {
                        return Some((Ok(change), (watch, backend, Some(projected), pending)));
                    }
                    match backend
                        .apply_watch_event(watch.recv().await?, &mut projected)
                        .await
                    {
                        Ok(changes) => pending = changes,
                        Err(error) => {
                            return Some((Err(error), (watch, backend, Some(projected), pending)));
                        }
                    }
                }
            },
        );
        Ok(Box::pin(stream))
    }
}

fn merge_instance(existing: Option<&GearInstance>, incoming: &GearInstance) -> GearInstance {
    let mut merged = GearInstance::new(incoming.gear.clone(), incoming.instance_id);
    merged.control = incoming
        .control
        .clone()
        .or_else(|| existing.and_then(|instance| instance.control.clone()));
    merged.grpc_services = if incoming.grpc_services.is_empty() {
        existing.map_or_else(HashMap::new, |instance| instance.grpc_services.clone())
    } else {
        incoming.grpc_services.clone()
    };
    merged.version.clone_from(&incoming.version);
    merged.rest_endpoint = incoming
        .rest_endpoint
        .clone()
        .or_else(|| existing.and_then(|instance| instance.rest_endpoint.clone()));
    merged.openapi_spec_hash = incoming
        .openapi_spec_hash
        .clone()
        .or_else(|| existing.and_then(|instance| instance.openapi_spec_hash.clone()));
    merged.labels = if incoming.labels.is_empty() {
        existing.map_or_else(BTreeMap::new, |instance| instance.labels.clone())
    } else {
        incoming.labels.clone()
    };
    merged
}

fn from_gear_instance(instance: &GearInstance, lease: StoredLease) -> StoredInstance {
    StoredInstance {
        gear: instance.gear.clone(),
        instance_id: instance.instance_id,
        control: instance
            .control
            .as_ref()
            .map(|endpoint| endpoint.uri.clone()),
        grpc_services: instance
            .grpc_services
            .iter()
            .map(|(name, endpoint)| (name.clone(), endpoint.uri.clone()))
            .collect(),
        version: instance.version.clone(),
        rest_endpoint: instance
            .rest_endpoint
            .as_ref()
            .map(|endpoint| endpoint.uri.clone()),
        openapi_spec_hash: instance.openapi_spec_hash.clone(),
        labels: instance.labels.clone(),
        reported_state: lease.reported_state,
        generation: lease.generation,
        session_id: lease.session_id,
        lease_id: lease.lease_id,
        registration_revision: lease.registration_revision,
        publication_fence: None,
    }
}

fn to_gear_instance(stored: &StoredInstance) -> GearInstance {
    let mut instance = GearInstance::new(stored.gear.clone(), stored.instance_id);
    instance.control = stored.control.as_ref().map(Endpoint::from_uri);
    instance.grpc_services = stored
        .grpc_services
        .iter()
        .map(|(name, uri)| (name.clone(), Endpoint::from_uri(uri.clone())))
        .collect();
    instance.version.clone_from(&stored.version);
    instance.rest_endpoint = stored.rest_endpoint.as_ref().map(Endpoint::from_uri);
    instance
        .openapi_spec_hash
        .clone_from(&stored.openapi_spec_hash);
    instance.labels = stored.labels.clone();
    instance.reported_state = Some(stored.reported_state.into());
    instance
}

fn parse_instance_key(key: &str) -> Option<(String, Uuid)> {
    parse_record_segments(key.strip_prefix(INSTANCE_PREFIX)?)
}

fn parse_record_key(key: &str) -> Option<(String, Uuid)> {
    let key = key
        .strip_prefix(INSTANCE_PREFIX)
        .or_else(|| key.strip_prefix(LEASE_PREFIX))?;
    parse_record_segments(key)
}

fn parse_record_segments(key: &str) -> Option<(String, Uuid)> {
    let (gear, id) = key.split_once('/')?;
    Some((
        String::from_utf8(unhex(gear)?).ok()?,
        Uuid::parse_str(id).ok()?,
    ))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(char::from(DIGITS[usize::from(byte >> 4)]));
        encoded.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    encoded
}

fn unhex(value: &str) -> Option<Vec<u8>> {
    if !value.len().is_multiple_of(2) {
        return None;
    }
    value
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let digit = |byte: u8| match byte {
                b'0'..=b'9' => Some(byte - b'0'),
                b'a'..=b'f' => Some(byte - b'a' + 10),
                b'A'..=b'F' => Some(byte - b'A' + 10),
                _ => None,
            };
            Some(digit(pair[0])? * 16 + digit(pair[1])?)
        })
        .collect()
}

fn parse_u64(value: &[u8]) -> Result<u64, DirectoryBackendError> {
    std::str::from_utf8(value)
        .map_err(|error| unavailable(error.into()))?
        .parse()
        .map_err(|error| unavailable(anyhow::Error::new(error)))
}

fn lease_storage_ttl(ttl: Duration, grace: Duration) -> Ttl {
    Ttl::Of(
        ttl.saturating_add(grace)
            .saturating_add(LEASE_RETENTION_MARGIN),
    )
}

fn remaining_lease_ttl(
    lease: StoredLease,
    grace: Duration,
    now: SystemTime,
) -> Result<Option<Ttl>, DirectoryBackendError> {
    let visible_until = from_millis(lease.lease_expires_at_ms)?
        .checked_add(grace)
        .ok_or_else(|| unavailable(anyhow::anyhow!("lease deadline overflow")))?;
    Ok(visible_until
        .duration_since(now)
        .ok()
        .filter(|remaining| !remaining.is_zero())
        .map(|remaining| Ttl::Of(remaining.saturating_add(LEASE_RETENTION_MARGIN))))
}

fn to_millis(time: SystemTime) -> Result<u64, DirectoryBackendError> {
    let millis = time
        .duration_since(UNIX_EPOCH)
        .map_err(|error| unavailable(error.into()))?
        .as_millis();
    u64::try_from(millis).map_err(|error| unavailable(error.into()))
}

fn from_millis(millis: u64) -> Result<SystemTime, DirectoryBackendError> {
    UNIX_EPOCH
        .checked_add(Duration::from_millis(millis))
        .ok_or_else(|| unavailable(anyhow::anyhow!("stored lease deadline overflow")))
}

/// Names the holder of a shared claim in a conflict. The claim does not record
/// its publishers, and this replica has no policy that lists them.
const SHARED_CLAIM_HOLDER: &str = "several gears (shared under scoped_contracts)";

fn conflict(service: &str, owner: String) -> DirectoryBackendError {
    DirectoryBackendError::Conflict(GrpcServiceNameConflict {
        service_name: service.to_owned(),
        owner,
        recoverable: true,
    })
}

fn session_validation_error(error: anyhow::Error) -> DirectoryBackendError {
    match error.downcast::<DirectoryInvalidArgument>() {
        Ok(error) => DirectoryBackendError::InvalidSession(error),
        Err(error) => unavailable(error),
    }
}

fn unavailable(error: anyhow::Error) -> DirectoryBackendError {
    DirectoryBackendError::Unavailable(error)
}

#[cfg(all(test, feature = "integration"))]
#[path = "../../../tests/integration/cache_directory_backend.rs"]
mod integration_tests;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "shared_claim_tests.rs"]
mod shared_claim_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use cluster_sdk::cache::{CacheFeatures, CacheWatch, ClusterCacheBackend};
    use cluster_sdk::error::ClusterError;
    use futures_util::StreamExt;
    use standalone_cluster_plugin::StandaloneClusterPlugin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    fn test_instance(gear: &str, id: Uuid, service: &str) -> Arc<GearInstance> {
        Arc::new(
            GearInstance::new(gear, id)
                .with_grpc_service(service, Endpoint::http("127.0.0.1", 50051))
                .with_reported_state(ReportedState::Serving),
        )
    }

    enum MutationValue {
        Exact(Option<Vec<u8>>),
        Any,
    }

    pub(super) struct MutationGate {
        key: String,
        value: MutationValue,
        pub(super) entered: tokio::sync::Notify,
        pub(super) resume: tokio::sync::Notify,
        armed: std::sync::atomic::AtomicBool,
    }

    impl MutationGate {
        fn new(key: String, value: Option<Vec<u8>>) -> Arc<Self> {
            Self::with_value_match(key, MutationValue::Exact(value))
        }

        pub(super) fn any_value(key: String) -> Arc<Self> {
            Self::with_value_match(key, MutationValue::Any)
        }

        fn with_value_match(key: String, value: MutationValue) -> Arc<Self> {
            Arc::new(Self {
                key,
                value,
                entered: tokio::sync::Notify::new(),
                resume: tokio::sync::Notify::new(),
                armed: std::sync::atomic::AtomicBool::new(true),
            })
        }

        async fn pause(&self, key: &str, value: Option<&[u8]>) {
            let matches_value = match &self.value {
                MutationValue::Exact(expected) => value == expected.as_deref(),
                MutationValue::Any => true,
            };
            if key == self.key && matches_value && self.armed.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                self.resume.notified().await;
            }
        }
    }

    struct ReadFault {
        key: String,
        fail_on: usize,
        reads: AtomicUsize,
    }

    impl ReadFault {
        fn new(key: String, fail_on: usize) -> Self {
            Self {
                key,
                fail_on,
                reads: AtomicUsize::new(0),
            }
        }

        fn check(&self, key: &str) -> Result<(), ClusterError> {
            if key == self.key && self.reads.fetch_add(1, Ordering::SeqCst) + 1 == self.fail_on {
                return Err(ClusterError::InvalidConfig {
                    reason: "injected cache failure".into(),
                });
            }
            Ok(())
        }
    }

    pub(super) struct CountingCache {
        inner: Arc<dyn ClusterCacheBackend>,
        clock_trusted: std::sync::atomic::AtomicBool,
        pub(super) reads: AtomicUsize,
        pub(super) mutations: AtomicUsize,
        pub(super) gate: Option<Arc<MutationGate>>,
        read_gate: Option<Arc<MutationGate>>,
        read_fault: Option<ReadFault>,
        delete_fault: Option<ReadFault>,
        value_cas_fault: Option<ReadFault>,
        value_cas_ack_fault: Option<ReadFault>,
    }

    impl CountingCache {
        pub(super) fn new(inner: Arc<dyn ClusterCacheBackend>) -> Self {
            Self {
                inner,
                clock_trusted: std::sync::atomic::AtomicBool::new(true),
                reads: AtomicUsize::new(0),
                mutations: AtomicUsize::new(0),
                gate: None,
                read_gate: None,
                read_fault: None,
                delete_fault: None,
                value_cas_fault: None,
                value_cas_ack_fault: None,
            }
        }

        pub(super) fn reset(&self) {
            self.reads.store(0, Ordering::SeqCst);
            self.mutations.store(0, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl ClusterCacheBackend for CountingCache {
        fn consistency(&self) -> CacheConsistency {
            self.inner.consistency()
        }

        fn features(&self) -> CacheFeatures {
            self.inner.features()
        }

        fn deadline_clock_trusted(&self) -> bool {
            self.clock_trusted.load(Ordering::SeqCst) && self.inner.deadline_clock_trusted()
        }

        async fn get(&self, key: &str) -> Result<Option<CacheEntry>, ClusterError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if let Some(fault) = &self.read_fault {
                fault.check(key)?;
            }
            let result = self.inner.get(key).await;
            if let Some(gate) = &self.read_gate {
                gate.pause(key, None).await;
            }
            result
        }

        async fn put(&self, request: PutRequest<'_>) -> Result<(), ClusterError> {
            self.mutations.fetch_add(1, Ordering::SeqCst);
            self.inner.put(request).await
        }

        async fn delete(&self, key: &str) -> Result<bool, ClusterError> {
            self.mutations.fetch_add(1, Ordering::SeqCst);
            self.inner.delete(key).await
        }

        async fn contains(&self, key: &str) -> Result<bool, ClusterError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.contains(key).await
        }

        async fn put_if_absent(
            &self,
            request: PutRequest<'_>,
        ) -> Result<Option<CacheEntry>, ClusterError> {
            self.mutations.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                gate.pause(request.key, None).await;
            }
            self.inner.put_if_absent(request).await
        }

        async fn compare_and_swap(
            &self,
            key: &str,
            expected_version: u64,
            new_value: &[u8],
            ttl: Ttl,
        ) -> Result<CacheEntry, ClusterError> {
            self.mutations.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                gate.pause(key, Some(new_value)).await;
            }
            self.inner
                .compare_and_swap(key, expected_version, new_value, ttl)
                .await
        }

        async fn compare_and_swap_value(
            &self,
            key: &str,
            expected_value: &[u8],
            new_value: &[u8],
            ttl: Ttl,
        ) -> Result<CacheEntry, ClusterError> {
            self.mutations.fetch_add(1, Ordering::SeqCst);
            if let Some(fault) = &self.value_cas_fault
                && let Err(error) = fault.check(key)
            {
                if let Some(gate) = &self.gate {
                    gate.pause(key, None).await;
                }
                return Err(error);
            }
            if let Some(gate) = &self.gate {
                gate.pause(key, Some(new_value)).await;
            }
            let updated = self
                .inner
                .compare_and_swap_value(key, expected_value, new_value, ttl)
                .await?;
            if let Some(fault) = &self.value_cas_ack_fault {
                fault.check(key)?;
            }
            Ok(updated)
        }

        async fn compare_and_swap_value_before(
            &self,
            key: &str,
            expected_value: &[u8],
            new_value: &[u8],
            ttl: Ttl,
            deadline_unix_ms: u64,
        ) -> Result<CacheEntry, ClusterError> {
            self.mutations.fetch_add(1, Ordering::SeqCst);
            if let Some(fault) = &self.value_cas_fault
                && let Err(error) = fault.check(key)
            {
                if let Some(gate) = &self.gate {
                    gate.pause(key, None).await;
                }
                return Err(error);
            }
            if let Some(gate) = &self.gate {
                gate.pause(key, Some(new_value)).await;
            }
            let updated = self
                .inner
                .compare_and_swap_value_before(
                    key,
                    expected_value,
                    new_value,
                    ttl,
                    deadline_unix_ms,
                )
                .await?;
            if let Some(fault) = &self.value_cas_ack_fault {
                fault.check(key)?;
            }
            Ok(updated)
        }

        async fn compare_and_delete(
            &self,
            key: &str,
            expected_value: &[u8],
        ) -> Result<bool, ClusterError> {
            self.mutations.fetch_add(1, Ordering::SeqCst);
            if let Some(fault) = &self.delete_fault {
                fault.check(key)?;
            }
            self.inner.compare_and_delete(key, expected_value).await
        }

        async fn watch(&self, key: &str) -> Result<CacheWatch, ClusterError> {
            self.inner.watch(key).await
        }

        async fn watch_prefix(&self, prefix: &str) -> Result<CacheWatch, ClusterError> {
            self.inner.watch_prefix(prefix).await
        }

        async fn watch_prefix_with_values(
            &self,
            prefix: &str,
            value_prefix: &str,
        ) -> Result<CacheWatch, ClusterError> {
            self.inner
                .watch_prefix_with_values(prefix, value_prefix)
                .await
        }

        async fn scan_prefix(&self, prefix: &str) -> Result<Vec<String>, ClusterError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if let Some(fault) = &self.read_fault {
                fault.check(prefix)?;
            }
            self.inner.scan_prefix(prefix).await
        }

        async fn probe(&self) -> Result<(), ClusterError> {
            self.inner.probe().await
        }
    }

    #[tokio::test]
    async fn leases_and_generations_round_trip_through_shared_cache() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start standalone cache");
        let backend = CacheDirectoryBackend::new(plugin.cache(), Duration::from_secs(2))
            .expect("linearizable cache");
        let id = Uuid::new_v4();

        let first = backend
            .test_register(
                test_instance("gear-a", id, "example.Service"),
                Duration::from_secs(10),
                Duration::from_secs(2),
            )
            .await
            .expect("register instance");
        let heartbeat = backend
            .test_heartbeat(
                "gear-a",
                id,
                ReportedState::Draining,
                Duration::from_secs(10),
                Duration::from_secs(2),
            )
            .await
            .expect("heartbeat")
            .expect("registered lease");
        assert_eq!(heartbeat.generation, first.generation);
        assert!(heartbeat.revision > first.revision);
        assert_eq!(
            backend
                .load_all(Duration::from_secs(2))
                .await
                .expect("load records")
                .len(),
            1
        );

        backend
            .test_deregister("gear-a", id)
            .await
            .expect("deregister")
            .expect("record existed");
        assert!(
            backend
                .get_entry(&CacheDirectoryBackend::instance_key("gear-a", id))
                .await
                .expect("read instance key")
                .is_none(),
            "deregistration removes the stored instance after a state-changing heartbeat"
        );
        let second = backend
            .test_register(
                test_instance("gear-a", id, "example.Service"),
                Duration::from_secs(10),
                Duration::from_secs(2),
            )
            .await
            .expect("register new generation");
        assert!(second.generation > first.generation);

        let another_id = Uuid::new_v4();
        let third = backend
            .test_register(
                test_instance("gear-a", another_id, "example.OtherService"),
                Duration::from_secs(10),
                Duration::from_secs(2),
            )
            .await
            .expect("register another instance");
        assert_eq!(
            backend
                .test_deregister("gear-a", another_id)
                .await
                .expect("deregister another instance")
                .expect("another instance existed")
                .generation,
            third.generation
        );
        let fourth = backend
            .test_register(
                test_instance("gear-a", another_id, "example.OtherService"),
                Duration::from_secs(10),
                Duration::from_secs(2),
            )
            .await
            .expect("register another instance again");
        assert!(fourth.generation > third.generation);
        let mut generation_keys = plugin
            .cache()
            .scan_prefix(GENERATION_SEQUENCE_PREFIX)
            .await
            .expect("scan generation metadata");
        generation_keys.sort();
        let mut expected_generation_keys = vec![
            format!("{GENERATION_SEQUENCE_PREFIX}{:02x}", id.as_bytes()[0]),
            format!(
                "{GENERATION_SEQUENCE_PREFIX}{:02x}",
                another_id.as_bytes()[0]
            ),
        ];
        expected_generation_keys.sort();
        expected_generation_keys.dedup();
        assert_eq!(
            generation_keys, expected_generation_keys,
            "generation metadata must use bounded UUID shards, not one permanent key per instance"
        );
        plugin.stop().await;
    }

    #[tokio::test]
    async fn new_replica_reloads_persistent_records_from_shared_cache() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start standalone cache");
        let id = Uuid::new_v4();
        let original = CacheDirectoryBackend::new(plugin.cache(), Duration::from_secs(2))
            .expect("linearizable cache");
        let registered = original
            .test_register(
                test_instance("gear-a", id, "example.Service"),
                Duration::from_secs(10),
                Duration::from_secs(2),
            )
            .await
            .expect("register instance");
        drop(original);

        let restarted = CacheDirectoryBackend::new(plugin.cache(), Duration::from_secs(2))
            .expect("linearizable cache");
        let restored = restarted
            .load_all(Duration::from_secs(2))
            .await
            .expect("restore startup snapshot");
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].generation, registered.generation);
        assert_eq!(restored[0].instance.gear, "gear-a");
        assert!(
            restored[0]
                .instance
                .grpc_services
                .contains_key("example.Service")
        );
        plugin.stop().await;
    }

    #[tokio::test]
    async fn steady_state_heartbeat_uses_one_mutation_and_no_cache_reads() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start standalone cache");
        let cache = Arc::new(CountingCache::new(plugin.cache()));
        let backend = CacheDirectoryBackend::new(cache.clone(), Duration::from_secs(2))
            .expect("linearizable cache");
        let id = Uuid::new_v4();
        backend
            .test_register(
                test_instance("gear-a", id, "example.Service"),
                Duration::from_secs(10),
                Duration::from_secs(2),
            )
            .await
            .expect("register instance");
        cache.reset();

        backend
            .test_heartbeat(
                "gear-a",
                id,
                ReportedState::Serving,
                Duration::from_secs(10),
                Duration::from_secs(2),
            )
            .await
            .expect("heartbeat")
            .expect("registered lease");

        assert_eq!(cache.reads.load(Ordering::SeqCst), 0);
        assert_eq!(cache.mutations.load(Ordering::SeqCst), 1);
        plugin.stop().await;
    }

    #[tokio::test]
    async fn failed_update_cleanup_preserves_a_live_registration() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start standalone cache");
        let backend = CacheDirectoryBackend::new(plugin.cache(), Duration::from_secs(2))
            .expect("linearizable cache");
        let id = Uuid::new_v4();
        backend
            .test_register(
                test_instance("gear-a", id, "example.Service"),
                Duration::from_secs(10),
                Duration::from_secs(2),
            )
            .await
            .expect("register instance");
        let (stored, lease, _, _) = backend
            .load_instance("gear-a", id)
            .await
            .expect("load registration")
            .expect("registration exists");

        let _ = backend
            .cleanup_failed_registration(
                &("gear-a".to_owned(), id),
                Some(&stored),
                lease,
                LeaseWriteOptions {
                    session_id: Uuid::nil(),
                    lease_id: Uuid::nil(),
                    preserve_existing: true,
                    ttl: Duration::from_secs(10),
                    grace: Duration::from_secs(2),
                },
            )
            .await;

        assert_eq!(
            backend
                .load_all(Duration::from_secs(2))
                .await
                .expect("load records")
                .len(),
            1
        );
        plugin.stop().await;
    }

    #[tokio::test]
    async fn stale_registration_cannot_recreate_a_deleted_lease_generation() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start standalone cache");
        let backend = CacheDirectoryBackend::new(plugin.cache(), Duration::from_secs(2))
            .expect("linearizable cache");
        let id = Uuid::new_v4();
        let first = backend
            .test_register(
                test_instance("gear-a", id, "example.Service"),
                Duration::from_secs(10),
                Duration::from_secs(2),
            )
            .await
            .expect("register instance");
        let (_, _, old_lease, _) = backend
            .load_instance("gear-a", id)
            .await
            .expect("load registration")
            .expect("registration exists");

        assert!(
            backend
                .cache
                .compare_and_delete(
                    &CacheDirectoryBackend::lease_key("gear-a", id),
                    &old_lease.value,
                )
                .await
                .expect("remove lease")
        );
        assert!(
            backend
                .write_lease(
                    "gear-a",
                    id,
                    first.generation,
                    Some(ReportedState::Serving),
                    LeaseWriteOptions {
                        session_id: first.session_id,
                        lease_id: first.lease_id,
                        preserve_existing: true,
                        ttl: Duration::from_secs(10),
                        grace: Duration::from_secs(2),
                    },
                )
                .await
                .is_err(),
            "an in-flight registration must not revive its removed generation"
        );
        assert!(
            backend
                .get_entry(&CacheDirectoryBackend::lease_key("gear-a", id))
                .await
                .expect("read lease")
                .is_none()
        );

        let successor = backend
            .register(
                test_instance("gear-a", id, "example.Service"),
                RegistrationRequest {
                    session_id: Uuid::now_v7(),
                    lease: None,
                },
                Duration::from_secs(10),
                Duration::from_secs(2),
            )
            .await
            .expect("retry as a fresh registration");
        assert!(successor.generation > first.generation);
        plugin.stop().await;
    }

    #[tokio::test]
    async fn competing_gears_cannot_both_claim_one_service() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start standalone cache");
        let cache: Arc<dyn ClusterCacheBackend> = plugin.cache();
        let backend_a = CacheDirectoryBackend::new(Arc::clone(&cache), Duration::from_secs(2))
            .expect("linearizable cache");
        let backend_b =
            CacheDirectoryBackend::new(cache, Duration::from_secs(2)).expect("linearizable cache");

        let (a, b) = tokio::join!(
            backend_a.test_register(
                test_instance("gear-a", Uuid::new_v4(), "example.Service"),
                Duration::from_secs(10),
                Duration::from_secs(2),
            ),
            backend_b.test_register(
                test_instance("gear-b", Uuid::new_v4(), "example.Service"),
                Duration::from_secs(10),
                Duration::from_secs(2),
            ),
        );
        assert_ne!(a.is_ok(), b.is_ok());
        assert!(matches!(
            (a, b),
            (Err(DirectoryBackendError::Conflict(_)), Ok(_))
                | (Ok(_), Err(DirectoryBackendError::Conflict(_)))
        ));
        plugin.stop().await;
    }

    #[tokio::test]
    async fn delayed_heartbeat_cannot_extend_a_retained_lease_after_cutoff() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let ttl = Duration::from_secs(2);
        let grace = Duration::ZERO;
        let id = Uuid::new_v4();
        let lease_key = CacheDirectoryBackend::lease_key("gear", id);
        let cache = plugin.cache();
        let gate = MutationGate::any_value(lease_key.clone());
        let mut delayed_cache = CountingCache::new(cache.clone());
        delayed_cache.gate = Some(Arc::clone(&gate));
        let backend = CacheDirectoryBackend::new(cache.clone(), grace).unwrap();
        let registered = backend
            .test_register(test_instance("gear", id, "example.Service"), ttl, grace)
            .await
            .unwrap();
        let writer = CacheDirectoryBackend::new(Arc::new(delayed_cache), grace).unwrap();
        writer.load_all(grace).await.unwrap();
        let original = cache.get(&lease_key).await.unwrap().unwrap();
        let owner = registered.owner();
        let heartbeat = tokio::spawn(async move {
            writer
                .heartbeat("gear", id, owner, ReportedState::Draining, ttl, grace)
                .await
        });
        tokio::time::timeout(ttl, gate.entered.notified())
            .await
            .unwrap();
        let delay = registered
            .lease_expires_at
            .duration_since(SystemTime::now())
            .unwrap_or_default();
        tokio::time::sleep(delay + Duration::from_millis(5)).await;
        // The durable key still exists, and no janitor or other reader closed it.
        assert_eq!(cache.get(&lease_key).await.unwrap(), Some(original.clone()));
        gate.resume.notify_one();
        let result = heartbeat.await.unwrap();
        assert!(matches!(result, Err(DirectoryBackendError::Unavailable(_))));
        assert_eq!(cache.get(&lease_key).await.unwrap(), Some(original));

        tokio::time::sleep(CLOSURE_CLOCK_MARGIN).await;
        assert!(
            backend
                .heartbeat(
                    "gear",
                    id,
                    registered.owner(),
                    ReportedState::Serving,
                    ttl,
                    grace
                )
                .await
                .unwrap()
                .is_none()
        );
        assert!(cache.get(&lease_key).await.unwrap().is_none());
        plugin.stop().await;
    }

    #[tokio::test]
    async fn snapshot_hides_a_lapsed_projection_until_a_timely_renewal_arrives() {
        use toolkit::directory::DirectoryClient;
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let ttl = Duration::from_secs(2);
        let grace = Duration::ZERO;
        let writer = CacheDirectoryBackend::new(plugin.cache(), grace).unwrap();
        let reader = Arc::new(CacheDirectoryBackend::new(plugin.cache(), grace).unwrap());
        let manager = Arc::new(toolkit::runtime::GearManager::new().with_lease_policy(ttl, grace));
        let replica = Arc::new(crate::replica::DirectoryReplica::new(Arc::clone(&manager)));
        let client = crate::directory_client::ReplicatedDirectoryClient::new(
            Arc::clone(&replica),
            reader.clone(),
        );
        let id = Uuid::new_v4();
        let mut old = writer
            .test_register(
                Arc::new(
                    GearInstance::new("gear", id)
                        .with_grpc_service("example.Service", Endpoint::http("127.0.0.1", 9000))
                        .with_rest_endpoint(Endpoint::http("127.0.0.1", 8080)),
                ),
                ttl,
                grace,
            )
            .await
            .unwrap();
        let current = writer
            .heartbeat("gear", id, old.owner(), ReportedState::Serving, ttl, grace)
            .await
            .unwrap()
            .unwrap();
        // Make the held snapshot's deadline elapse while the replica is
        // missing the backend's accepted newer revision.
        old.lease_expires_at = SystemTime::now() - Duration::from_secs(1);
        replica.replace_snapshot(vec![old.clone()], Instant::now());
        assert!(client.resolve_rest_service("gear").await.is_err());
        assert!(
            client
                .resolve_grpc_service("example.Service")
                .await
                .is_err()
        );
        assert!(client.list_all_instances().await.unwrap().is_empty());
        replica.sweep(Instant::now());

        let snapshot = reader.load_all(grace).await.unwrap();
        replica.replace_snapshot(snapshot, Instant::now());
        assert!(client.resolve_rest_service("gear").await.is_ok());
        assert!(client.resolve_grpc_service("example.Service").await.is_ok());

        writer.deregister("gear", id, old.owner()).await.unwrap();
        replica.replace_snapshot(reader.load_all(grace).await.unwrap(), Instant::now());
        replica.apply_change(current).unwrap();
        replica.replace_snapshot(vec![old], Instant::now());
        assert!(client.resolve_rest_service("gear").await.is_err());
        assert!(
            client
                .resolve_grpc_service("example.Service")
                .await
                .is_err()
        );
        plugin.stop().await;
    }

    #[tokio::test]
    async fn untrusted_deadline_clock_hides_routes_and_never_closes_a_lease() {
        use toolkit::directory::DirectoryClient;
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let ttl = Duration::from_secs(30);
        let grace = Duration::ZERO;
        let id = Uuid::new_v4();
        let cache = Arc::new(CountingCache::new(plugin.cache()));
        let backend = Arc::new(CacheDirectoryBackend::new(cache.clone(), grace).unwrap());
        let manager = Arc::new(toolkit::runtime::GearManager::new().with_lease_policy(ttl, grace));
        let replica = Arc::new(crate::replica::DirectoryReplica::new(Arc::clone(&manager)));
        let client = crate::directory_client::ReplicatedDirectoryClient::new(
            Arc::clone(&replica),
            backend.clone(),
        );
        let request = toolkit::directory::RegisterInstanceInfo::new("gear", id.to_string())
            .with_grpc_services(vec![(
                "example.Service".into(),
                toolkit::directory::ServiceEndpoint::new("http://127.0.0.1:9000"),
            )])
            .with_rest_endpoint(toolkit::directory::ServiceEndpoint::new(
                "http://127.0.0.1:8080",
            ))
            .with_reported_state(toolkit::directory::ReportedState::Serving);
        let owner = client
            .register_with_lease(request.clone())
            .await
            .unwrap()
            .lease;
        assert!(client.resolve_rest_service("gear").await.is_ok());
        assert!(client.resolve_grpc_service("example.Service").await.is_ok());

        let key = CacheDirectoryBackend::lease_key("gear", id);
        let mut stored: StoredLease =
            CacheDirectoryBackend::decode(&cache.get(&key).await.unwrap().unwrap().value).unwrap();
        stored.lease_expires_at_ms =
            to_millis(SystemTime::now() - Duration::from_secs(10)).unwrap();
        let value = CacheDirectoryBackend::encode(&stored).unwrap();
        cache
            .put(PutRequest {
                key: &key,
                value: &value,
                ttl: Ttl::Indefinite,
            })
            .await
            .unwrap();
        cache.clock_trusted.store(false, Ordering::SeqCst);

        assert!(client.resolve_rest_service("gear").await.is_err());
        assert!(
            client
                .resolve_grpc_service("example.Service")
                .await
                .is_err()
        );
        assert!(client.list_all_instances().await.unwrap().is_empty());
        assert!(manager.pick_instance_round_robin("gear").is_none());
        assert!(client.register_with_lease(request).await.is_err());
        assert!(matches!(
            backend
                .heartbeat("gear", id, owner, ReportedState::Draining, ttl, grace)
                .await,
            Err(DirectoryBackendError::Unavailable(_))
        ));
        assert!(matches!(
            backend.janitor(grace).await,
            Err(DirectoryBackendError::Unavailable(_))
        ));
        assert_eq!(cache.get(&key).await.unwrap().unwrap().value, value);

        replica.replace_snapshot(backend.load_all(grace).await.unwrap(), Instant::now());
        cache.clock_trusted.store(true, Ordering::SeqCst);
        assert!(client.resolve_rest_service("gear").await.is_err());
        assert!(
            client
                .resolve_grpc_service("example.Service")
                .await
                .is_err()
        );
        backend.janitor(grace).await.unwrap();
        replica.replace_snapshot(backend.load_all(grace).await.unwrap(), Instant::now());
        assert!(cache.get(&key).await.unwrap().is_none());
        assert!(client.resolve_rest_service("gear").await.is_err());
        plugin.stop().await;
    }

    #[tokio::test]
    async fn closure_rejects_a_wall_time_sample_taken_during_a_clock_step() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let cache = Arc::new(CountingCache::new(plugin.cache()));
        let grace = Duration::from_secs(2);
        let ttl = Duration::from_secs(30);
        let backend = CacheDirectoryBackend::new(cache.clone(), grace).unwrap();
        let id = Uuid::new_v4();
        let key = CacheDirectoryBackend::lease_key("gear", id);
        backend
            .test_register(Arc::new(GearInstance::new("gear", id)), ttl, grace)
            .await
            .unwrap();
        let entry = cache.get(&key).await.unwrap().unwrap();
        let lease = CacheDirectoryBackend::decode::<StoredLease>(&entry.value).unwrap();
        // Inject a forward-stepped sample past the logical cutoff. The
        // provider detects the step when Directory validates this sample.
        let stepped_sample = lease.cutoff(grace).unwrap() + CLOSURE_CLOCK_MARGIN;
        cache.clock_trusted.store(false, Ordering::SeqCst);
        assert!(matches!(
            backend
                .close_expired_lease(&key, &entry, lease, grace, stepped_sample)
                .await,
            Err(DirectoryBackendError::Unavailable(_))
        ));
        assert_eq!(cache.get(&key).await.unwrap(), Some(entry));
        plugin.stop().await;
    }

    #[tokio::test]
    async fn retry_waits_for_a_reserved_create_and_recovers_its_original_lease() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let cache = plugin.cache();
        let ttl = Duration::from_secs(30);
        let grace = Duration::from_secs(2);
        let id = Uuid::new_v4();
        let instance = Arc::new(GearInstance::new("gear", id));
        let request = RegistrationRequest {
            session_id: Uuid::now_v7(),
            lease: None,
        };
        let mut delayed_cache = CountingCache::new(cache.clone());
        // Pause the create on its first lease write, after its receipt was
        // published. The retry cannot know if the write will complete.
        let lease_gate = MutationGate::new(CacheDirectoryBackend::lease_key("gear", id), None);
        delayed_cache.gate = Some(Arc::clone(&lease_gate));
        let writer = CacheDirectoryBackend::new(Arc::new(delayed_cache), grace).unwrap();
        let reader = CacheDirectoryBackend::new(cache, grace).unwrap();
        let pending = tokio::spawn({
            let instance = Arc::clone(&instance);
            async move { writer.register(instance, request, ttl, grace).await }
        });
        tokio::time::timeout(ttl, lease_gate.entered.notified())
            .await
            .unwrap();
        assert!(matches!(
            reader
                .register(Arc::clone(&instance), request, ttl, grace)
                .await,
            Err(DirectoryBackendError::Unavailable(_))
        ));
        lease_gate.resume.notify_one();
        let registered = pending.await.unwrap().unwrap();
        let recovered = reader
            .register(instance, request, ttl, grace)
            .await
            .unwrap();
        assert_eq!(recovered.owner(), registered.owner());
        assert_eq!(recovered.revision, registered.revision);
        assert_eq!(recovered.lease_expires_at, registered.lease_expires_at);
        plugin.stop().await;
    }

    #[tokio::test]
    async fn abandoned_provisional_lease_does_not_fence_the_replacement_session() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let cache = plugin.cache();
        let grace = Duration::from_secs(2);
        let backend = CacheDirectoryBackend::new(cache.clone(), grace).unwrap();
        let id = Uuid::new_v4();
        let ttl = Duration::from_secs(30);
        let request = RegistrationRequest {
            session_id: Uuid::now_v7(),
            lease: None,
        };
        let key = ("gear".to_owned(), id);
        let session_key = format!(
            "{SESSION_PREFIX}{}/{}",
            CacheDirectoryBackend::lease_key("gear", id),
            request.session_id
        );
        let now = SystemTime::now();
        let deadline_ms = to_millis(now - CLOSURE_CLOCK_MARGIN - Duration::from_secs(1)).unwrap();
        let retention_until = now + Duration::from_secs(60);
        let retain_until_ms = to_millis(retention_until).unwrap();
        let value = CacheDirectoryBackend::encode(&SessionReceipt::Pending {
            attempt_id: Uuid::new_v4(),
            deadline_ms,
            retain_until_ms,
        })
        .unwrap();
        let pending = PendingSession {
            key: session_key,
            value,
            deadline_ms,
            retention_until,
        };
        cache
            .put(PutRequest {
                key: &pending.key,
                value: &pending.value,
                ttl: pending.ttl(),
            })
            .await
            .unwrap();
        let instance = Arc::new(GearInstance::new("gear", id));
        assert!(matches!(
            backend
                .register(Arc::clone(&instance), request, ttl, grace)
                .await,
            Err(DirectoryBackendError::NotFound)
        ));
        let receipt = cache.get(&pending.key).await.unwrap().unwrap();
        assert!(matches!(
            SessionReceipt::decode(&receipt.value).unwrap(),
            SessionReceipt::Abandoned
        ));
        let replacement = RegistrationRequest {
            session_id: Uuid::now_v7(),
            lease: None,
        };
        let replacement_session_key = format!(
            "{SESSION_PREFIX}{}/{}",
            CacheDirectoryBackend::lease_key("gear", id),
            replacement.session_id,
        );
        let gate = MutationGate::new(CacheDirectoryBackend::generation_key(id), None);
        let mut delayed_cache = CountingCache::new(cache.clone());
        delayed_cache.gate = Some(Arc::clone(&gate));
        let competing = CacheDirectoryBackend::new(Arc::new(delayed_cache), grace).unwrap();
        let create = tokio::spawn({
            let instance = Arc::clone(&instance);
            async move { competing.register(instance, replacement, ttl, grace).await }
        });
        tokio::time::timeout(ttl, gate.entered.notified())
            .await
            .unwrap();
        assert!(cache.get(&replacement_session_key).await.unwrap().is_some());

        // The original writer may still acquire a provisional lease while
        // paused between its receipt write and the initial lease write. It
        // can no longer publish, because Abandoned wins the receipt CAS.
        let (provisional, _) = backend
            .write_fresh_lease(
                &key,
                None,
                LeaseWriteOptions {
                    session_id: request.session_id,
                    lease_id: Uuid::new_v4(),
                    preserve_existing: false,
                    ttl,
                    grace,
                },
            )
            .await
            .unwrap();
        gate.resume.notify_one();
        assert!(matches!(
            create.await.unwrap(),
            Err(DirectoryBackendError::FreshLeaseContended)
        ));
        assert!(cache.get(&replacement_session_key).await.unwrap().is_none());

        assert!(backend.acquire_session(&pending).await.is_err());
        assert!(backend.load_all(grace).await.unwrap().is_empty());
        backend
            .cleanup_failed_fresh_registration(&key, None, provisional)
            .await;
        let registered = backend
            .register(instance, replacement, ttl, grace)
            .await
            .unwrap();
        assert_eq!(registered.session_id, replacement.session_id);
        plugin.stop().await;
    }

    #[tokio::test]
    async fn an_exhausted_session_with_confirmed_absence_can_be_replaced() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let ttl = Duration::from_secs(30);
        let grace = Duration::from_secs(2);
        let backend = CacheDirectoryBackend::new(plugin.cache(), grace).unwrap();
        let instance = Arc::new(GearInstance::new("gear", Uuid::new_v4()));
        let backdated = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .checked_sub(Duration::from_hours(2))
            .unwrap();
        let session_id = Uuid::new_v7(uuid::Timestamp::from_unix(
            uuid::NoContext,
            backdated.as_secs(),
            backdated.subsec_nanos(),
        ));
        let request = RegistrationRequest {
            session_id,
            lease: None,
        };
        assert!(matches!(
            backend
                .register(Arc::clone(&instance), request, ttl, grace)
                .await,
            Err(DirectoryBackendError::NotFound)
        ));
        backend.test_register(instance, ttl, grace).await.unwrap();
        plugin.stop().await;
    }

    #[tokio::test]
    async fn stale_replica_cannot_heartbeat_a_successor_generation() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start standalone cache");
        let cache: Arc<dyn ClusterCacheBackend> = plugin.cache();
        let old_replica = CacheDirectoryBackend::new(Arc::clone(&cache), Duration::from_secs(2))
            .expect("linearizable cache");
        let current_replica =
            CacheDirectoryBackend::new(cache, Duration::from_secs(2)).expect("linearizable cache");
        let id = Uuid::new_v4();

        let first = old_replica
            .test_register(
                test_instance("gear-a", id, "example.Service"),
                Duration::from_secs(10),
                Duration::from_secs(2),
            )
            .await
            .expect("first registration");
        current_replica
            .test_deregister("gear-a", id)
            .await
            .expect("deregister old generation");
        let successor = current_replica
            .test_register(
                test_instance("gear-a", id, "example.Service"),
                Duration::from_secs(10),
                Duration::from_secs(2),
            )
            .await
            .expect("successor registration");
        assert!(successor.generation > first.generation);

        assert!(matches!(
            old_replica
                .heartbeat(
                    "gear-a",
                    id,
                    first.owner(),
                    ReportedState::Serving,
                    Duration::from_secs(10),
                    Duration::from_secs(2),
                )
                .await,
            Err(DirectoryBackendError::LeaseConflict)
        ));
        plugin.stop().await;
    }

    #[tokio::test]
    async fn change_feed_delivers_remote_instance_updates() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start standalone cache");
        let backend = CacheDirectoryBackend::new(plugin.cache(), Duration::from_secs(2))
            .expect("linearizable cache");
        let mut changes = backend.changes().await.expect("subscribe");
        backend
            .test_register(
                test_instance("gear-a", Uuid::new_v4(), "example.Service"),
                Duration::from_secs(10),
                Duration::from_secs(2),
            )
            .await
            .expect("register instance");

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let change = changes
                    .next()
                    .await
                    .expect("stream remains open")
                    .expect("valid change");
                if matches!(change, DirectoryChange::Upsert(_)) {
                    break;
                }
            }
        })
        .await
        .expect("registration change arrives");
        plugin.stop().await;
    }

    #[tokio::test]
    async fn first_heartbeat_after_snapshot_applies_with_no_cache_reads() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start standalone cache");
        let ttl = Duration::from_secs(10);
        let grace = Duration::from_secs(2);
        let writer_cache = Arc::new(CountingCache::new(plugin.cache()));
        let writer = CacheDirectoryBackend::new(writer_cache.clone(), grace).expect("writer");
        let reader_cache = Arc::new(CountingCache::new(plugin.cache()));
        let reader = CacheDirectoryBackend::new(reader_cache.clone(), grace).expect("reader");
        let id = Uuid::new_v4();
        writer
            .test_register(
                Arc::new(
                    GearInstance::new("gear-a", id)
                        .with_grpc_service("example.Service", Endpoint::http("127.0.0.1", 50051))
                        .with_reported_state(ReportedState::Starting),
                ),
                ttl,
                grace,
            )
            .await
            .expect("register starting instance");
        let mut changes = reader.changes().await.expect("subscribe before snapshot");
        let snapshot = reader.load_all(grace).await.expect("load initial record");
        let replica = crate::replica::DirectoryReplica::new(Arc::new(
            toolkit::runtime::GearManager::new().with_lease_policy(ttl, grace),
        ));
        replica.replace_snapshot(snapshot, std::time::Instant::now());
        writer_cache.reset();
        reader_cache.reset();

        let renewed = writer
            .test_heartbeat("gear-a", id, ReportedState::Draining, ttl, grace)
            .await
            .expect("heartbeat")
            .expect("registered lease");

        let change = tokio::time::timeout(Duration::from_secs(2), changes.next())
            .await
            .expect("heartbeat change arrives")
            .expect("stream remains open")
            .expect("valid change");
        let DirectoryChange::Renew(record) = change else {
            panic!("heartbeat should renew the lease from the snapshot");
        };
        assert_eq!(record.generation, renewed.generation);
        assert_eq!(record.revision, renewed.revision);
        assert_eq!(record.lease_expires_at, renewed.lease_expires_at);
        assert_eq!(
            record.instance.reported_state,
            Some(ReportedState::Draining)
        );
        assert!(replica.apply_renewal(record).expect("apply renewal"));
        let instances = replica.manager().instances_of("gear-a");
        assert_eq!(
            instances[0].state(),
            toolkit::runtime::InstanceState::Draining
        );
        assert!(instances[0].grpc_services.contains_key("example.Service"));
        assert_eq!(writer_cache.reads.load(Ordering::SeqCst), 0);
        assert_eq!(writer_cache.mutations.load(Ordering::SeqCst), 1);
        assert_eq!(reader_cache.reads.load(Ordering::SeqCst), 0);

        plugin.stop().await;
    }

    #[tokio::test]
    async fn older_value_events_leave_the_newest_lease_and_cas_hint_intact() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start cache");
        let ttl = Duration::from_secs(10);
        let grace = Duration::from_secs(2);
        let writer = CacheDirectoryBackend::new(plugin.cache(), grace).expect("writer");
        let reader_cache = Arc::new(CountingCache::new(plugin.cache()));
        let reader = CacheDirectoryBackend::new(reader_cache.clone(), grace).expect("reader");
        let id = Uuid::new_v4();
        let lease_key = CacheDirectoryBackend::lease_key("gear-a", id);
        writer
            .test_register(test_instance("gear-a", id, "example.Service"), ttl, grace)
            .await
            .expect("register");
        let older = plugin.cache().get(&lease_key).await.unwrap().unwrap();
        let newest = writer
            .test_heartbeat("gear-a", id, ReportedState::Draining, ttl, grace)
            .await
            .expect("renew")
            .expect("live instance");
        let snapshot = reader.load_all(grace).await.expect("snapshot");
        let [record] = snapshot.as_slice() else {
            panic!("expected one registration");
        };
        let key = ("gear-a".to_owned(), id);
        let mut projected = HashMap::from([(
            key.clone(),
            FeedRecord {
                record: record.clone(),
            },
        )]);
        reader_cache.reset();
        let changes = reader
            .apply_watch_event(
                CacheWatchEvent::ChangedWithValue {
                    key: lease_key,
                    entry: older,
                },
                &mut projected,
            )
            .await
            .expect("discard older event");
        assert!(changes.is_empty());
        assert_eq!(projected[&key].record.revision, newest.revision);
        assert_eq!(reader_cache.reads.load(Ordering::SeqCst), 0);
        reader
            .test_heartbeat("gear-a", id, ReportedState::Serving, ttl, grace)
            .await
            .expect("renew without a stale CAS hint")
            .expect("live instance");
        assert_eq!(reader_cache.reads.load(Ordering::SeqCst), 0);
        assert_eq!(reader_cache.mutations.load(Ordering::SeqCst), 1);
        plugin.stop().await;
    }

    #[tokio::test]
    async fn known_remote_renewal_fetches_only_the_lease() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start cache");
        let grace = Duration::from_secs(2);
        let ttl = Duration::from_secs(10);
        let writer = CacheDirectoryBackend::new(plugin.cache(), grace).expect("writer");
        let counting = Arc::new(CountingCache::new(plugin.cache()));
        let reader = CacheDirectoryBackend::new(counting.clone(), grace).expect("reader");
        let id = Uuid::new_v4();
        writer
            .test_register(test_instance("gear-a", id, "example.Service"), ttl, grace)
            .await
            .expect("register");
        let mut projected = HashMap::new();
        reader
            .apply_cache_event(
                CacheEvent::Changed {
                    key: CacheDirectoryBackend::instance_key("gear-a", id),
                },
                grace,
                &mut projected,
            )
            .await
            .expect("learn instance");

        let lease_key = CacheDirectoryBackend::lease_key("gear-a", id);
        let renewed = writer
            .test_heartbeat("gear-a", id, ReportedState::Draining, ttl, grace)
            .await
            .expect("renew")
            .expect("live instance");
        counting.reset();
        let changes = reader
            .apply_cache_event(
                CacheEvent::Changed {
                    key: lease_key.clone(),
                },
                grace,
                &mut projected,
            )
            .await
            .expect("apply renewal");
        let [DirectoryChange::Renew(record)] = changes.as_slice() else {
            panic!("expected lease-only renewal");
        };
        assert_eq!(record.revision, renewed.revision);
        assert_eq!(
            record.instance.reported_state,
            Some(ReportedState::Draining)
        );
        assert!(
            record
                .instance
                .grpc_services
                .contains_key("example.Service")
        );
        assert_eq!(counting.reads.load(Ordering::SeqCst), 1);

        counting.reset();
        reader
            .test_heartbeat("gear-a", id, ReportedState::Serving, ttl, grace)
            .await
            .expect("renew on reader")
            .expect("live instance");
        assert_eq!(counting.mutations.load(Ordering::SeqCst), 1);
        assert_eq!(counting.reads.load(Ordering::SeqCst), 0);

        // A later registration keeps this generation but can change metadata.
        writer
            .test_register(
                Arc::new(
                    GearInstance::new("gear-a", id)
                        .with_grpc_service("example.Second", Endpoint::http("127.0.0.1", 50052)),
                ),
                ttl,
                grace,
            )
            .await
            .expect("update registration");
        let changes = reader
            .apply_cache_event(
                CacheEvent::Changed { key: lease_key },
                grace,
                &mut projected,
            )
            .await
            .expect("refresh changed registration");
        let [DirectoryChange::Upsert(record)] = changes.as_slice() else {
            panic!("registration must refresh metadata");
        };
        assert!(record.instance.grpc_services.contains_key("example.Second"));
        plugin.stop().await;
    }

    #[tokio::test]
    async fn claim_events_use_one_cache_read_for_all_affected_instances() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start cache");
        let grace = Duration::from_secs(2);
        let ttl = Duration::from_secs(10);
        let writer = CacheDirectoryBackend::new(plugin.cache(), grace).expect("writer");
        let counting = Arc::new(CountingCache::new(plugin.cache()));
        let reader = CacheDirectoryBackend::new(counting.clone(), grace).expect("reader");
        let replica = crate::replica::DirectoryReplica::new(Arc::new(
            toolkit::runtime::GearManager::new().with_lease_policy(ttl, grace),
        ));
        let service = "example.Affected";
        for _ in 0..64 {
            writer
                .test_register(test_instance("gear-a", Uuid::new_v4(), service), ttl, grace)
                .await
                .expect("register affected gear");
        }
        writer
            .test_register(
                test_instance("gear-b", Uuid::new_v4(), "example.Unrelated"),
                ttl,
                grace,
            )
            .await
            .expect("register unrelated gear");
        let snapshot = reader.load_all(grace).await.expect("load both gears");
        replica.replace_snapshot(snapshot, Instant::now());
        let mut projected = reader.feed_projection().await;
        let claim_key = CacheDirectoryBackend::claim_key(service);

        for owner in ["", "gear-a"] {
            plugin
                .cache()
                .put(PutRequest {
                    key: &claim_key,
                    value: &CacheDirectoryBackend::encode(&StoredClaim::Stable {
                        owner: owner.to_owned(),
                    })
                    .unwrap(),
                    ttl: Ttl::Indefinite,
                })
                .await
                .expect("change claim");

            counting.reset();
            let changes = reader
                .apply_cache_event(
                    CacheEvent::Changed {
                        key: claim_key.clone(),
                    },
                    grace,
                    &mut projected,
                )
                .await
                .expect("refresh claim");
            let [
                DirectoryChange::Claim {
                    service,
                    version,
                    owner: observed,
                },
            ] = changes.as_slice()
            else {
                panic!("one claim update should cover the entire gear");
            };
            replica
                .apply_claim(service.clone(), *version, observed.clone())
                .expect("apply claim");
            assert_eq!(counting.reads.load(Ordering::SeqCst), 1);
            let instances = replica.manager().instances_of("gear-a");
            assert_eq!(instances.len(), 64);
            for instance in instances {
                assert_eq!(
                    instance.grpc_services.contains_key(service),
                    !owner.is_empty()
                );
            }
            assert!(
                replica.manager().instances_of("gear-b")[0]
                    .grpc_services
                    .contains_key("example.Unrelated")
            );
        }
        plugin.stop().await;
    }

    #[tokio::test]
    async fn a_claim_refresh_after_a_direct_heartbeat_preserves_the_newer_lease() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let cache = plugin.cache();
        let ttl = Duration::from_secs(10);
        let grace = Duration::from_secs(2);
        let writer = CacheDirectoryBackend::new(cache.clone(), grace).unwrap();
        let service = "example.Service";
        let gear = "gear";
        let id = Uuid::new_v4();
        let record = writer
            .test_register(test_instance(gear, id, service), ttl, grace)
            .await
            .unwrap();

        let key = CacheDirectoryBackend::claim_key(service);
        let put_claim = |claim: StoredClaim| {
            let cache = cache.clone();
            let key = key.clone();
            async move {
                cache
                    .put(PutRequest {
                        key: &key,
                        value: &CacheDirectoryBackend::encode(&claim).unwrap(),
                        ttl: Ttl::Indefinite,
                    })
                    .await
                    .unwrap();
            }
        };
        put_claim(StoredClaim::Pending {
            owner: gear.to_owned(),
            previous_owner: None,
            token: Uuid::new_v4(),
            started_at_ms: to_millis(SystemTime::now()).unwrap(),
            shared: false,
        })
        .await;
        let replica = crate::replica::DirectoryReplica::new(Arc::new(
            toolkit::runtime::GearManager::new().with_lease_policy(ttl, grace),
        ));
        replica.replace_snapshot(writer.load_all(grace).await.unwrap(), Instant::now());
        assert!(
            replica.manager().instances_of(gear)[0]
                .grpc_services
                .is_empty()
        );

        put_claim(StoredClaim::Stable {
            owner: gear.to_owned(),
        })
        .await;
        let gate = MutationGate::new(key.clone(), None);
        let mut counted = CountingCache::new(cache);
        counted.read_gate = Some(gate.clone());
        let counted = Arc::new(counted);
        let reader = CacheDirectoryBackend::new(counted.clone(), grace).unwrap();
        let delayed = reader.clone();
        let refresh = tokio::spawn(async move {
            delayed
                .event_record(gear, id, grace)
                .await
                .unwrap()
                .unwrap()
                .record
        });
        tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("refresh has read the old lease and stopped at the claim");
        counted.reset();
        let renewed = reader
            .heartbeat(
                gear,
                id,
                record.owner(),
                ReportedState::Draining,
                ttl * 3,
                grace,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(counted.reads.load(Ordering::SeqCst), 0);
        assert!(replica.apply_renewal(renewed.clone()).unwrap());

        gate.resume.notify_one();
        let refreshed = refresh.await.unwrap();
        assert!(refreshed.revision < renewed.revision);
        replica.apply_change(refreshed).unwrap();
        let instances = replica.manager().instances_of(gear);
        assert!(instances[0].grpc_services.contains_key(service));
        assert_eq!(instances[0].reported_state, Some(ReportedState::Draining));
        assert_eq!(
            replica.held_lease_expires_at(gear, id),
            renewed.lease_expires_at
        );
        plugin.stop().await;
    }

    #[tokio::test]
    async fn cold_replica_renews_a_live_lease_and_rejects_an_unchanged_expired_lease() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start cache");
        let grace = Duration::ZERO;
        let ttl = Duration::from_secs(10);
        let writer = CacheDirectoryBackend::new(plugin.cache(), grace).expect("writer");
        let reader = CacheDirectoryBackend::new(plugin.cache(), grace).expect("reader");
        let id = Uuid::new_v4();
        let record = writer
            .test_register(test_instance("gear-a", id, "example.Service"), ttl, grace)
            .await
            .expect("register");
        let renewed = reader
            .heartbeat(
                "gear-a",
                id,
                record.owner(),
                ReportedState::Serving,
                ttl,
                grace,
            )
            .await
            .expect("cold heartbeat")
            .expect("live lease");
        assert_eq!(renewed.generation, record.generation);
        assert!(renewed.revision > record.revision);

        // Keep the expired value in the cache to exercise the directory's own
        // deadline check without timing the plugin's TTL sweeper.
        let lease_key = CacheDirectoryBackend::lease_key("gear-a", id);
        let lease = StoredLease {
            session_id: record.session_id,
            lease_id: record.lease_id,
            generation: record.generation,
            revision: renewed.revision + 1,
            registration_revision: record.revision,
            registration_attempt: None,
            lease_expires_at_ms: to_millis(SystemTime::now() - Duration::from_secs(2)).unwrap(),
            reported_state: ReportedValue::Serving,
        };
        let cache = plugin.cache();
        cache
            .put(PutRequest {
                key: &lease_key,
                value: &CacheDirectoryBackend::encode(&lease).unwrap(),
                ttl: Ttl::Indefinite,
            })
            .await
            .expect("store expired lease");
        reader.load_all(grace).await.expect("read expired value");
        assert!(
            reader
                .heartbeat(
                    "gear-a",
                    id,
                    record.owner(),
                    ReportedState::Serving,
                    ttl,
                    grace
                )
                .await
                .expect("expired lease should not cause retries")
                .is_none()
        );
        plugin.stop().await;
    }

    #[tokio::test]
    async fn superseded_registration_cannot_return_its_endpoint_with_the_new_revision() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let ttl = Duration::from_secs(10);
        let grace = Duration::from_secs(2);
        let id = Uuid::new_v4();
        let service = "example.Service";
        let writer = CacheDirectoryBackend::new(plugin.cache(), grace).unwrap();
        writer
            .test_register(test_instance("gear", id, service), ttl, grace)
            .await
            .unwrap();
        let stable = CacheDirectoryBackend::encode(&StoredClaim::Stable {
            owner: "gear".into(),
        })
        .unwrap();
        let gate = MutationGate::new(CacheDirectoryBackend::claim_key(service), Some(stable));
        let mut delayed_cache = CountingCache::new(plugin.cache());
        delayed_cache.gate = Some(Arc::clone(&gate));
        let delayed = CacheDirectoryBackend::new(Arc::new(delayed_cache), grace).unwrap();
        let pending = tokio::spawn(async move {
            delayed
                .test_register(
                    Arc::new(
                        GearInstance::new("gear", id)
                            .with_rest_endpoint(Endpoint::http("127.0.0.1", 50051)),
                    ),
                    ttl,
                    grace,
                )
                .await
        });
        tokio::time::timeout(ttl, gate.entered.notified())
            .await
            .unwrap();
        let replacement = writer
            .test_register(
                Arc::new(
                    GearInstance::new("gear", id)
                        .with_rest_endpoint(Endpoint::http("127.0.0.1", 50052)),
                ),
                ttl,
                grace,
            )
            .await
            .unwrap();
        gate.resume.notify_one();
        assert!(pending.await.unwrap().is_err());
        let current = writer.load_all(grace).await.unwrap().pop().unwrap();
        assert_eq!(
            current.registration_revision,
            replacement.registration_revision
        );
        assert!(
            current
                .instance
                .rest_endpoint
                .as_ref()
                .unwrap()
                .uri
                .contains("50052")
        );
        plugin.stop().await;
    }

    #[tokio::test]
    async fn split_snapshot_read_preserves_the_metadata_marker_and_newest_lease() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let ttl = Duration::from_secs(10);
        let grace = Duration::from_secs(2);
        let id = Uuid::new_v4();
        let writer = CacheDirectoryBackend::new(plugin.cache(), grace).unwrap();
        let before = writer
            .test_register(
                Arc::new(
                    GearInstance::new("gear", id)
                        .with_rest_endpoint(Endpoint::http("127.0.0.1", 50051)),
                ),
                ttl,
                grace,
            )
            .await
            .unwrap();
        let gate = MutationGate::new(CacheDirectoryBackend::instance_key("gear", id), None);
        let mut delayed_cache = CountingCache::new(plugin.cache());
        delayed_cache.read_gate = Some(Arc::clone(&gate));
        let reader = CacheDirectoryBackend::new(Arc::new(delayed_cache), grace).unwrap();
        let pending = tokio::spawn(async move { reader.load_all(grace).await });
        tokio::time::timeout(ttl, gate.entered.notified())
            .await
            .unwrap();
        let after = writer
            .test_register(
                Arc::new(
                    GearInstance::new("gear", id)
                        .with_rest_endpoint(Endpoint::http("127.0.0.1", 50052)),
                ),
                ttl,
                grace,
            )
            .await
            .unwrap();
        gate.resume.notify_one();
        let stale = pending.await.unwrap().unwrap().pop().unwrap();
        assert_eq!(stale.registration_revision, before.registration_revision);
        assert_eq!(stale.revision, after.revision);
        assert!(
            stale
                .instance
                .rest_endpoint
                .as_ref()
                .unwrap()
                .uri
                .contains("50051")
        );
        plugin.stop().await;
    }

    #[tokio::test]
    async fn renewal_projects_new_metadata_regardless_of_upsert_arrival_order() {
        use toolkit::directory::DirectoryClient;
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let ttl = Duration::from_secs(10);
        let grace = Duration::from_secs(2);
        let writer = CacheDirectoryBackend::new(plugin.cache(), grace).unwrap();
        for feed_first in [false, true] {
            let id = Uuid::new_v4();
            let reader = Arc::new(CacheDirectoryBackend::new(plugin.cache(), grace).unwrap());
            let manager =
                Arc::new(toolkit::runtime::GearManager::new().with_lease_policy(ttl, grace));
            let replica = Arc::new(crate::replica::DirectoryReplica::new(Arc::clone(&manager)));
            let client = crate::directory_client::ReplicatedDirectoryClient::new(
                Arc::clone(&replica),
                reader.clone(),
            );
            let original = writer
                .test_register(
                    Arc::new(
                        GearInstance::new("gear", id)
                            .with_rest_endpoint(Endpoint::http("127.0.0.1", 50051)),
                    ),
                    ttl,
                    grace,
                )
                .await
                .unwrap();
            reader.load_instance("gear", id).await.unwrap().unwrap();
            replica.apply_change(original).unwrap();
            let replacement = writer
                .test_register(
                    Arc::new(
                        GearInstance::new("gear", id)
                            .with_rest_endpoint(Endpoint::http("127.0.0.1", 50052)),
                    ),
                    ttl,
                    grace,
                )
                .await
                .unwrap();
            if feed_first {
                replica.apply_change(replacement.clone()).unwrap();
            }
            client
                .heartbeat("gear", &id.to_string(), replacement.owner(), None)
                .await
                .unwrap();
            if !feed_first {
                replica.apply_change(replacement.clone()).unwrap();
            }
            let instances = manager.instances_of("gear");
            assert!(
                instances[0]
                    .rest_endpoint
                    .as_ref()
                    .unwrap()
                    .uri
                    .contains("50052")
            );
            assert_eq!(instances[0].reported_state, Some(ReportedState::Serving));
            let (_, lease, _, _) = writer.load_instance("gear", id).await.unwrap().unwrap();
            assert!(lease.revision > replacement.revision);
        }
        plugin.stop().await;
    }

    #[tokio::test]
    async fn partial_registration_merges_with_concurrent_metadata_and_lease() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let ttl = Duration::from_secs(10);
        let grace = Duration::from_secs(2);
        let id = Uuid::new_v4();
        let writer = CacheDirectoryBackend::new(plugin.cache(), grace).unwrap();
        writer
            .test_register(
                Arc::new(
                    test_instance("gear", id, "example.OldService")
                        .as_ref()
                        .clone()
                        .with_rest_endpoint(Endpoint::http("127.0.0.1", 50051)),
                ),
                ttl,
                grace,
            )
            .await
            .unwrap();
        let gate = MutationGate::new(CacheDirectoryBackend::lease_key("gear", id), None);
        let mut delayed_cache = CountingCache::new(plugin.cache());
        delayed_cache.read_gate = Some(Arc::clone(&gate));
        let delayed = CacheDirectoryBackend::new(Arc::new(delayed_cache), grace).unwrap();
        let control = Endpoint::http("127.0.0.1", 50053);
        let update = Arc::new(GearInstance::new("gear", id).with_control(control.clone()));
        let pending = tokio::spawn(async move { delayed.test_register(update, ttl, grace).await });
        tokio::time::timeout(ttl, gate.entered.notified())
            .await
            .unwrap();

        let rest = Endpoint::http("127.0.0.1", 50052);
        writer
            .test_register(
                Arc::new(
                    GearInstance::new("gear", id)
                        .with_rest_endpoint(rest.clone())
                        .with_grpc_service("example.NewService", rest.clone()),
                ),
                ttl,
                grace,
            )
            .await
            .unwrap();
        writer
            .test_heartbeat("gear", id, ReportedState::Draining, ttl, grace)
            .await
            .unwrap()
            .unwrap();
        gate.resume.notify_one();
        let current = pending.await.unwrap().unwrap();
        assert_eq!(current.instance.control.as_ref().unwrap().uri, control.uri);
        assert_eq!(
            current.instance.rest_endpoint.as_ref().unwrap().uri,
            rest.uri
        );
        assert_eq!(
            current.instance.reported_state,
            Some(ReportedState::Draining)
        );
        assert_eq!(current.instance.grpc_services.len(), 1);
        assert!(
            current
                .instance
                .grpc_services
                .contains_key("example.NewService")
        );
        assert_eq!(
            writer
                .claim_owner("example.NewService")
                .await
                .unwrap()
                .as_deref(),
            Some("gear"),
        );
        plugin.stop().await;
    }

    #[tokio::test]
    async fn old_metadata_keeps_renewing_after_a_failed_live_update() {
        use toolkit::directory::DirectoryClient;
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let ttl = Duration::from_secs(10);
        let grace = Duration::from_secs(2);
        let id = Uuid::new_v4();
        let cache = Arc::new(CountingCache::new(plugin.cache()));
        let writer = Arc::new(CacheDirectoryBackend::new(cache.clone(), grace).unwrap());
        let manager = Arc::new(toolkit::runtime::GearManager::new().with_lease_policy(ttl, grace));
        let replica = Arc::new(crate::replica::DirectoryReplica::new(Arc::clone(&manager)));
        let client = crate::directory_client::ReplicatedDirectoryClient::new(
            Arc::clone(&replica),
            writer.clone(),
        );
        let original = writer
            .test_register(
                Arc::new(
                    GearInstance::new("gear", id)
                        .with_rest_endpoint(Endpoint::http("127.0.0.1", 50051)),
                ),
                ttl,
                grace,
            )
            .await
            .unwrap();
        replica.apply_change(original.clone()).unwrap();
        client
            .heartbeat("gear", &id.to_string(), original.owner(), None)
            .await
            .unwrap();
        let mut faulty = CountingCache::new(plugin.cache());
        faulty.value_cas_fault = Some(ReadFault::new(
            CacheDirectoryBackend::instance_key("gear", id),
            1,
        ));
        let failing_writer = CacheDirectoryBackend::new(Arc::new(faulty), grace).unwrap();
        let failed = failing_writer
            .test_register(
                Arc::new(
                    GearInstance::new("gear", id)
                        .with_rest_endpoint(Endpoint::http("127.0.0.1", 50052)),
                ),
                ttl,
                grace,
            )
            .await;
        assert!(failed.is_err());

        client
            .heartbeat(
                "gear",
                &id.to_string(),
                original.owner(),
                Some(toolkit::directory::ReportedState::Draining),
            )
            .await
            .unwrap();
        cache.reset();
        client
            .heartbeat(
                "gear",
                &id.to_string(),
                original.owner(),
                Some(toolkit::directory::ReportedState::Draining),
            )
            .await
            .unwrap();
        assert_eq!(cache.reads.load(Ordering::SeqCst), 0);
        assert_eq!(cache.mutations.load(Ordering::SeqCst), 1);

        let current = &manager.instances_of("gear")[0];
        assert_eq!(current.reported_state, Some(ReportedState::Draining));
        assert!(
            current
                .rest_endpoint
                .as_ref()
                .unwrap()
                .uri
                .contains("50051")
        );
        let loaded = writer.load_all(grace).await.unwrap().pop().unwrap();
        assert_eq!(loaded.registration_revision, original.registration_revision);
        assert!(loaded.revision >= original.revision + 3);
        plugin.stop().await;
    }

    #[tokio::test]
    async fn lost_lease_write_acknowledgement_allows_read_free_renewals() {
        use toolkit::directory::DirectoryClient;
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let ttl = Duration::from_secs(10);
        let grace = Duration::from_secs(2);
        let id = Uuid::new_v4();
        let writer = CacheDirectoryBackend::new(plugin.cache(), grace).unwrap();
        let original = writer
            .test_register(test_instance("gear", id, "example.OldService"), ttl, grace)
            .await
            .unwrap();
        let lease_key = CacheDirectoryBackend::lease_key("gear", id);
        let mut faulty = CountingCache::new(plugin.cache());
        faulty.value_cas_ack_fault = Some(ReadFault::new(lease_key.clone(), 1));
        let cache = Arc::new(faulty);
        let recovering = Arc::new(CacheDirectoryBackend::new(cache.clone(), grace).unwrap());
        let manager = Arc::new(toolkit::runtime::GearManager::new().with_lease_policy(ttl, grace));
        let replica = Arc::new(crate::replica::DirectoryReplica::new(Arc::clone(&manager)));
        let client = crate::directory_client::ReplicatedDirectoryClient::new(
            Arc::clone(&replica),
            recovering.clone(),
        );
        replica.apply_change(original).unwrap();
        let updated = recovering
            .test_register(test_instance("gear", id, "example.NewService"), ttl, grace)
            .await
            .unwrap();
        replica.apply_change(updated.clone()).unwrap();
        let entry = plugin.cache().get(&lease_key).await.unwrap().unwrap();
        let acquired: StoredLease = CacheDirectoryBackend::decode(&entry.value).unwrap();
        assert!(acquired.registration_attempt.is_some());
        for _ in 0..2 {
            cache.reset();
            client
                .heartbeat("gear", &id.to_string(), updated.owner(), None)
                .await
                .unwrap();
            assert_eq!(cache.reads.load(Ordering::SeqCst), 0);
            assert_eq!(cache.mutations.load(Ordering::SeqCst), 1);
        }
        let entry = plugin.cache().get(&lease_key).await.unwrap().unwrap();
        let renewed: StoredLease = CacheDirectoryBackend::decode(&entry.value).unwrap();
        assert_eq!(renewed.registration_attempt, acquired.registration_attempt);
        assert_eq!(renewed.registration_revision, updated.registration_revision);
        assert_eq!(renewed.revision, updated.revision + 2);
        plugin.stop().await;
    }

    #[tokio::test]
    async fn ambiguous_lease_error_cannot_adopt_a_competing_write_at_the_same_revision() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let ttl = Duration::from_secs(10);
        let grace = Duration::from_secs(2);
        let id = Uuid::new_v4();
        let writer = CacheDirectoryBackend::new(plugin.cache(), grace).unwrap();
        let original = writer
            .test_register(test_instance("gear", id, "example.Original"), ttl, grace)
            .await
            .unwrap();
        let lease_key = CacheDirectoryBackend::lease_key("gear", id);
        let gate = MutationGate::new(lease_key.clone(), None);
        let mut faulty = CountingCache::new(plugin.cache());
        faulty.value_cas_fault = Some(ReadFault::new(lease_key.clone(), 1));
        faulty.gate = Some(Arc::clone(&gate));
        let delayed = CacheDirectoryBackend::new(Arc::new(faulty), grace).unwrap();
        let failed = tokio::spawn(async move {
            delayed
                .test_register(test_instance("gear", id, "example.Failed"), ttl, grace)
                .await
        });
        tokio::time::timeout(ttl, gate.entered.notified())
            .await
            .unwrap();
        let winner = writer
            .test_register(test_instance("gear", id, "example.Winner"), ttl, grace)
            .await
            .unwrap();
        assert_eq!(winner.registration_revision, original.revision + 1);
        let before = plugin.cache().get(&lease_key).await.unwrap().unwrap();
        gate.resume.notify_one();
        assert!(failed.await.unwrap().is_err());
        assert_eq!(
            plugin.cache().get(&lease_key).await.unwrap().unwrap(),
            before
        );
        let current = writer.load_all(grace).await.unwrap().pop().unwrap();
        assert!(
            current
                .instance
                .grpc_services
                .contains_key("example.Winner")
        );
        assert!(
            !current
                .instance
                .grpc_services
                .contains_key("example.Failed")
        );
        plugin.stop().await;
    }

    #[tokio::test]
    async fn lost_metadata_write_acknowledgement_keeps_the_committed_registration() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let ttl = Duration::from_secs(10);
        let grace = Duration::from_secs(2);
        let id = Uuid::new_v4();
        let writer = CacheDirectoryBackend::new(plugin.cache(), grace).unwrap();
        writer
            .test_register(test_instance("gear", id, "example.OldService"), ttl, grace)
            .await
            .unwrap();
        let mut faulty = CountingCache::new(plugin.cache());
        let metadata_key = CacheDirectoryBackend::instance_key("gear", id);
        faulty.value_cas_ack_fault = Some(ReadFault::new(metadata_key.clone(), 1));
        // Reconciliation must find the publication if its immediate readback also fails.
        faulty.read_fault = Some(ReadFault::new(metadata_key, 3));
        let recovering = CacheDirectoryBackend::new(Arc::new(faulty), grace).unwrap();
        let updated = recovering
            .test_register(test_instance("gear", id, "example.NewService"), ttl, grace)
            .await
            .unwrap();
        let current = writer.load_all(grace).await.unwrap().pop().unwrap();
        assert_eq!(current.registration_revision, updated.registration_revision);
        assert!(
            current
                .instance
                .grpc_services
                .contains_key("example.NewService")
        );
        let renewed = writer
            .test_heartbeat("gear", id, ReportedState::Serving, ttl, grace)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(renewed.registration_revision, updated.registration_revision);
        plugin.stop().await;
    }

    #[tokio::test]
    async fn failed_registration_reconciliation_leaves_a_concurrent_successor_untouched() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let ttl = Duration::from_secs(10);
        let grace = Duration::from_secs(2);
        let id = Uuid::new_v4();
        let key = ("gear".to_owned(), id);
        let writer = CacheDirectoryBackend::new(plugin.cache(), grace).unwrap();
        let first = writer
            .test_register(test_instance("gear", id, "example.OldService"), ttl, grace)
            .await
            .unwrap();
        let (failed, _) = writer
            .write_lease(
                "gear",
                id,
                first.generation,
                None,
                LeaseWriteOptions {
                    session_id: first.session_id,
                    lease_id: first.lease_id,
                    preserve_existing: true,
                    ttl,
                    grace,
                },
            )
            .await
            .unwrap();
        let lease_key = CacheDirectoryBackend::lease_key("gear", id);
        let repair = CacheDirectoryBackend::encode(&StoredLease {
            revision: failed.revision + 1,
            registration_revision: first.registration_revision,
            registration_attempt: None,
            ..failed
        })
        .unwrap();
        let gate = MutationGate::new(lease_key.clone(), Some(repair));
        let mut delayed_cache = CountingCache::new(plugin.cache());
        delayed_cache.gate = Some(Arc::clone(&gate));
        let delayed = CacheDirectoryBackend::new(Arc::new(delayed_cache), grace).unwrap();
        let cleanup = tokio::spawn(async move {
            delayed
                .reconcile_failed_live_registration(&key, failed, grace)
                .await
        });
        tokio::time::timeout(ttl, gate.entered.notified())
            .await
            .unwrap();
        let successor = writer
            .register(
                test_instance("gear", id, "example.NewService"),
                RegistrationRequest {
                    session_id: first.session_id,
                    lease: Some(first.owner()),
                },
                ttl,
                grace,
            )
            .await
            .unwrap();
        let before = plugin.cache().get(&lease_key).await.unwrap().unwrap();
        gate.resume.notify_one();
        assert!(cleanup.await.unwrap().unwrap().is_none());
        assert_eq!(
            plugin.cache().get(&lease_key).await.unwrap().unwrap(),
            before
        );
        let current = writer.load_all(grace).await.unwrap().pop().unwrap();
        assert_eq!(
            current.registration_revision,
            successor.registration_revision
        );
        plugin.stop().await;
    }

    #[tokio::test]
    async fn rollback_revokes_a_lease_renewed_before_claim_finalization_fails() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let ttl = Duration::from_secs(10);
        let grace = Duration::from_secs(2);
        let id = Uuid::new_v4();
        let service = "example.Service";
        let claim_key = CacheDirectoryBackend::claim_key(service);
        let stable = CacheDirectoryBackend::encode(&StoredClaim::Stable {
            owner: "gear".into(),
        })
        .unwrap();
        let gate = MutationGate::new(claim_key.clone(), Some(stable));
        let mut delayed_cache = CountingCache::new(plugin.cache());
        delayed_cache.gate = Some(Arc::clone(&gate));
        let delayed = CacheDirectoryBackend::new(Arc::new(delayed_cache), grace).unwrap();
        let pending = tokio::spawn(async move {
            delayed
                .test_register(test_instance("gear", id, service), ttl, grace)
                .await
        });
        tokio::time::timeout(ttl, gate.entered.notified())
            .await
            .unwrap();
        let reader = CacheDirectoryBackend::new(plugin.cache(), grace).unwrap();
        reader
            .test_heartbeat("gear", id, ReportedState::Serving, ttl, grace)
            .await
            .unwrap()
            .unwrap();
        let vacant = CacheDirectoryBackend::encode(&StoredClaim::Stable {
            owner: String::new(),
        })
        .unwrap();
        plugin
            .cache()
            .put(PutRequest {
                key: &claim_key,
                value: &vacant,
                ttl: Ttl::Indefinite,
            })
            .await
            .unwrap();
        gate.resume.notify_one();
        assert!(pending.await.unwrap().is_err());
        let lease_key = CacheDirectoryBackend::lease_key("gear", id);
        assert!(plugin.cache().get(&lease_key).await.unwrap().is_none());
        assert!(
            reader
                .register(
                    test_instance("gear", id, service),
                    RegistrationRequest {
                        session_id: Uuid::now_v7(),
                        lease: None
                    },
                    ttl,
                    grace
                )
                .await
                .is_ok()
        );
        plugin.stop().await;
    }

    #[tokio::test]
    async fn committed_deregistration_removes_local_routes_when_cleanup_fails() {
        use toolkit::directory::{DirectoryClient, RegisterInstanceInfo};
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let id = Uuid::new_v4();
        let mut faulty = CountingCache::new(plugin.cache());
        faulty.delete_fault = Some(ReadFault::new(
            CacheDirectoryBackend::instance_key("gear", id),
            1,
        ));
        let backend =
            Arc::new(CacheDirectoryBackend::new(Arc::new(faulty), Duration::from_secs(2)).unwrap());
        let manager = Arc::new(toolkit::runtime::GearManager::new());
        let replica = Arc::new(crate::replica::DirectoryReplica::new(Arc::clone(&manager)));
        let client = crate::directory_client::ReplicatedDirectoryClient::new(replica, backend);
        let owner = client
            .register_with_lease(RegisterInstanceInfo::new("gear", id.to_string()))
            .await
            .unwrap()
            .lease;
        assert_eq!(manager.instances_of("gear").len(), 1);
        client
            .deregister_instance("gear", &id.to_string(), owner)
            .await
            .unwrap();
        assert!(manager.instances_of("gear").is_empty());
        client
            .deregister_instance("gear", &id.to_string(), owner)
            .await
            .unwrap();
        plugin.stop().await;
    }

    #[tokio::test]
    async fn committed_heartbeat_is_acknowledged_when_local_recovery_fails() {
        use toolkit::directory::DirectoryClient;
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let ttl = Duration::from_secs(10);
        let grace = Duration::from_secs(2);
        let id = Uuid::new_v4();
        let mut faulty = CountingCache::new(plugin.cache());
        faulty.read_fault = Some(ReadFault::new(
            CacheDirectoryBackend::instance_key("gear", id),
            2,
        ));
        let backend = Arc::new(CacheDirectoryBackend::new(Arc::new(faulty), grace).unwrap());
        let registered = backend
            .test_register(test_instance("gear", id, "example.Service"), ttl, grace)
            .await
            .unwrap();
        let manager = Arc::new(toolkit::runtime::GearManager::new());
        let replica = Arc::new(crate::replica::DirectoryReplica::new(Arc::clone(&manager)));
        let client = crate::directory_client::ReplicatedDirectoryClient::new(replica, backend);
        client
            .heartbeat("gear", &id.to_string(), registered.owner(), None)
            .await
            .unwrap();
        assert!(manager.instances_of("gear").is_empty());
        let reader = CacheDirectoryBackend::new(plugin.cache(), grace).unwrap();
        let (_, lease, _, _) = reader.load_instance("gear", id).await.unwrap().unwrap();
        assert!(lease.revision > registered.revision);
        plugin.stop().await;
    }

    #[tokio::test]
    async fn failed_takeover_recheck_restores_the_original_claim() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let grace = Duration::from_secs(2);
        let service = "example.Service";
        let stable = CacheDirectoryBackend::encode(&StoredClaim::Stable {
            owner: "old".into(),
        })
        .unwrap();
        plugin
            .cache()
            .put(PutRequest {
                key: &CacheDirectoryBackend::claim_key(service),
                value: &stable,
                ttl: Ttl::Indefinite,
            })
            .await
            .unwrap();
        let mut faulty = CountingCache::new(plugin.cache());
        faulty.read_fault = Some(ReadFault::new(
            CacheDirectoryBackend::instance_prefix_for_gear("old"),
            2,
        ));
        let backend = CacheDirectoryBackend::new(Arc::new(faulty), grace).unwrap();
        assert!(backend.reserve_claim(service, "new", grace).await.is_err());
        assert_eq!(
            backend.claim_owner(service).await.unwrap().as_deref(),
            Some("old")
        );
        assert!(
            backend
                .reserve_claim(service, "new", grace)
                .await
                .unwrap()
                .is_some()
        );
        plugin.stop().await;
    }

    #[tokio::test]
    async fn delayed_snapshot_read_preserves_the_replacement_heartbeat_cache() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start cache");
        let ttl = Duration::from_secs(10);
        let grace = Duration::from_secs(2);
        let id = Uuid::new_v4();
        let instance = Arc::new(GearInstance::new("gear", id));
        let writer = CacheDirectoryBackend::new(plugin.cache(), grace).unwrap();
        let old = writer
            .test_register(Arc::clone(&instance), ttl, grace)
            .await
            .expect("register first generation");

        let gate = MutationGate::new(CacheDirectoryBackend::lease_key("gear", id), None);
        let mut delayed_cache = CountingCache::new(plugin.cache());
        delayed_cache.read_gate = Some(Arc::clone(&gate));
        let reader = CacheDirectoryBackend::new(Arc::new(delayed_cache), grace).unwrap();
        let delayed = tokio::spawn({
            let reader = reader.clone();
            async move { reader.load_all(grace).await }
        });
        tokio::time::timeout(ttl, gate.entered.notified())
            .await
            .expect("snapshot read first lease");

        writer
            .test_deregister("gear", id)
            .await
            .expect("remove first generation")
            .expect("first record");
        let replacement = writer
            .test_register(instance, ttl, grace)
            .await
            .expect("register replacement");
        reader
            .apply_cache_event(
                CacheEvent::Changed {
                    key: CacheDirectoryBackend::instance_key("gear", id),
                },
                grace,
                &mut HashMap::new(),
            )
            .await
            .expect("feed refreshes replacement");

        gate.resume.notify_one();
        let stale_snapshot = delayed
            .await
            .expect("join stale scan")
            .expect("finish stale scan");
        assert_eq!(stale_snapshot[0].generation, old.generation);
        let renewed = reader
            .test_heartbeat("gear", id, ReportedState::Serving, ttl, grace)
            .await
            .expect("renew replacement")
            .expect("replacement is known");
        assert_eq!(renewed.generation, replacement.generation);

        // Simulate a missed removal followed by local expiration. The hint
        // and metadata share one entry and should disappear together.
        reader
            .prune_cached_leases(grace, renewed.lease_expires_at + grace)
            .await;
        assert!(reader.registrations.lock().await.is_empty());
        plugin.stop().await;
    }

    #[tokio::test]
    async fn delayed_generation_allocation_cannot_publish_past_a_successor_tombstone() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start cache");
        let ttl = Duration::from_secs(10);
        let grace = Duration::from_secs(2);
        let id = Uuid::new_v4();
        let instance = Arc::new(GearInstance::new("gear", id));
        let gate = MutationGate::new(CacheDirectoryBackend::lease_key("gear", id), None);
        let mut delayed_cache = CountingCache::new(plugin.cache());
        delayed_cache.gate = Some(Arc::clone(&gate));
        let delayed = CacheDirectoryBackend::new(Arc::new(delayed_cache), grace).unwrap();
        let writer = CacheDirectoryBackend::new(plugin.cache(), grace).unwrap();
        let pending = tokio::spawn({
            let instance = Arc::clone(&instance);
            async move { delayed.test_register(instance, ttl, grace).await }
        });
        tokio::time::timeout(ttl, gate.entered.notified())
            .await
            .expect("first registrar reached the lease write");
        let successor = writer
            .test_register(instance, ttl, grace)
            .await
            .expect("publish newer generation");
        writer
            .test_deregister("gear", id)
            .await
            .expect("deregister newer generation")
            .expect("registered successor");
        gate.resume.notify_one();
        let recovered = pending
            .await
            .expect("join first registrar")
            .expect("reallocate stale generation");

        assert!(recovered.generation > successor.generation);
        let manager = Arc::new(toolkit::runtime::GearManager::new());
        let replica = crate::replica::DirectoryReplica::new(Arc::clone(&manager));
        replica.apply_removal("gear", id, successor.generation);
        replica
            .apply_change(recovered)
            .expect("apply recovered registration");
        assert_eq!(manager.instances_of("gear").len(), 1);
        plugin.stop().await;
    }

    #[tokio::test]
    async fn concurrent_same_owner_confirmation_uses_the_winning_version_fence() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let cache = plugin.cache();
        let service = "example.Shared";
        let key = CacheDirectoryBackend::claim_key(service);
        let stable = CacheDirectoryBackend::encode(&StoredClaim::Stable {
            owner: "gear".into(),
        })
        .unwrap();
        let old = cache
            .put_if_absent(PutRequest {
                key: &key,
                value: &stable,
                ttl: Ttl::Indefinite,
            })
            .await
            .unwrap()
            .unwrap();
        let gate = MutationGate::new(key.clone(), Some(stable.clone()));
        let mut delayed = CountingCache::new(cache.clone());
        delayed.gate = Some(Arc::clone(&gate));
        let counted = Arc::new(delayed);
        let backend = CacheDirectoryBackend::new(counted.clone(), Duration::from_secs(2)).unwrap();
        let confirm =
            tokio::spawn(async move { backend.confirm_published_claim(service, "gear").await });
        tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .unwrap();

        let winner = cache
            .compare_and_swap(&key, old.version, &stable, Ttl::Indefinite)
            .await
            .unwrap();
        gate.resume.notify_one();
        confirm.await.unwrap().unwrap();
        assert_eq!(counted.reads.load(Ordering::SeqCst), 1);
        assert_eq!(counted.mutations.load(Ordering::SeqCst), 1);
        assert_eq!(cache.get(&key).await.unwrap(), Some(winner));

        let vacant = CacheDirectoryBackend::encode(&StoredClaim::Stable {
            owner: String::new(),
        })
        .unwrap();
        assert!(matches!(
            cache
                .compare_and_swap(&key, old.version, &vacant, Ttl::Indefinite)
                .await,
            Err(ClusterError::CasConflict { .. })
        ));
        plugin.stop().await;
    }

    #[tokio::test]
    async fn a_newer_empty_pending_or_foreign_claim_cannot_confirm_publication() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let cache = plugin.cache();
        let stable = CacheDirectoryBackend::encode(&StoredClaim::Stable {
            owner: "gear".into(),
        })
        .unwrap();
        for (service, replacement) in [
            (
                "example.Empty",
                StoredClaim::Stable {
                    owner: String::new(),
                },
            ),
            (
                "example.Pending",
                StoredClaim::Pending {
                    owner: "gear".into(),
                    previous_owner: None,
                    token: Uuid::new_v4(),
                    started_at_ms: 0,
                    shared: false,
                },
            ),
            (
                "example.Foreign",
                StoredClaim::Stable {
                    owner: "other".into(),
                },
            ),
        ] {
            let key = CacheDirectoryBackend::claim_key(service);
            let old = cache
                .put_if_absent(PutRequest {
                    key: &key,
                    value: &stable,
                    ttl: Ttl::Indefinite,
                })
                .await
                .unwrap()
                .unwrap();
            let gate = MutationGate::new(key.clone(), Some(stable.clone()));
            let mut delayed = CountingCache::new(cache.clone());
            delayed.gate = Some(Arc::clone(&gate));
            let backend =
                CacheDirectoryBackend::new(Arc::new(delayed), Duration::from_secs(2)).unwrap();
            let confirm =
                tokio::spawn(async move { backend.confirm_published_claim(service, "gear").await });
            tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
                .await
                .unwrap();

            let value = CacheDirectoryBackend::encode(&replacement).unwrap();
            let current = cache
                .compare_and_swap(&key, old.version, &value, Ttl::Indefinite)
                .await
                .unwrap();
            gate.resume.notify_one();
            assert!(matches!(
                confirm.await.unwrap(),
                Err(DirectoryBackendError::Conflict(_))
            ));
            assert_eq!(cache.get(&key).await.unwrap(), Some(current));
        }
        plugin.stop().await;
    }

    #[tokio::test]
    async fn published_same_gear_registration_fences_stale_claim_cleanup() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start cache");
        let ttl = Duration::from_secs(10);
        let grace = Duration::from_secs(2);
        let writer = CacheDirectoryBackend::new(plugin.cache(), grace).unwrap();
        for deregister in [false, true] {
            let service = if deregister {
                "example.Deregister"
            } else {
                "example.Janitor"
            };
            let old_id = Uuid::new_v4();
            writer
                .test_register(test_instance("gear", old_id, service), ttl, grace)
                .await
                .expect("publish original owner");
            if !deregister {
                // Simulate backend lease expiry while keeping the stable claim.
                plugin
                    .cache()
                    .delete(&CacheDirectoryBackend::lease_key("gear", old_id))
                    .await
                    .expect("expire previous owner");
            }

            let key = CacheDirectoryBackend::claim_key(service);
            let empty = CacheDirectoryBackend::encode(&StoredClaim::Stable {
                owner: String::new(),
            })
            .unwrap();
            let gate = MutationGate::new(key, Some(empty));
            let mut cleaning_cache = CountingCache::new(plugin.cache());
            cleaning_cache.gate = Some(Arc::clone(&gate));
            let cleaner = CacheDirectoryBackend::new(Arc::new(cleaning_cache), grace).unwrap();
            let cleanup = tokio::spawn(async move {
                if deregister {
                    cleaner.test_deregister("gear", old_id).await.map(|_| ())
                } else {
                    cleaner.janitor(grace).await
                }
            });
            tokio::time::timeout(ttl, gate.entered.notified())
                .await
                .expect("cleanup reached stale claim write");

            let id = Uuid::new_v4();
            writer
                .test_register(test_instance("gear", id, service), ttl, grace)
                .await
                .expect("publish new instance for same owner");
            gate.resume.notify_one();
            cleanup
                .await
                .expect("join cleanup")
                .expect("complete cleanup");

            assert_eq!(
                writer.claim_owner(service).await.unwrap().as_deref(),
                Some("gear")
            );
            assert!(writer.load_all(grace).await.unwrap().iter().any(|record| {
                record.instance.instance_id == id
                    && record.instance.grpc_services.contains_key(service)
            }));
        }
        plugin.stop().await;
    }

    #[tokio::test]
    async fn heartbeat_recovers_claim_filtered_metadata_on_read_model_miss() {
        use toolkit::directory::DirectoryClient;
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start cache");
        let ttl = Duration::from_secs(10);
        let grace = Duration::from_secs(2);
        let id = Uuid::new_v4();
        let service = "example.Service";
        let backend = Arc::new(CacheDirectoryBackend::new(plugin.cache(), grace).unwrap());
        let registered = backend
            .test_register(test_instance("gear", id, service), ttl, grace)
            .await
            .expect("publish original registration");
        let claim_key = CacheDirectoryBackend::claim_key(service);
        let vacant = CacheDirectoryBackend::encode(&StoredClaim::Stable {
            owner: String::new(),
        })
        .unwrap();
        plugin
            .cache()
            .put(PutRequest {
                key: &claim_key,
                value: &vacant,
                ttl: Ttl::Indefinite,
            })
            .await
            .expect("simulate a claim awaiting reconciliation");

        let manager = Arc::new(toolkit::runtime::GearManager::new().with_lease_policy(ttl, grace));
        let replica = Arc::new(crate::replica::DirectoryReplica::new(Arc::clone(&manager)));
        let client = crate::directory_client::ReplicatedDirectoryClient::new(replica, backend);
        client
            .heartbeat("gear", &id.to_string(), registered.owner(), None)
            .await
            .expect("renew a known backend lease");
        let recovered = manager.instances_of("gear");
        assert_eq!(recovered.len(), 1);
        assert!(recovered[0].grpc_services.is_empty());
        plugin.stop().await;
    }

    #[tokio::test]
    async fn deleted_cache_keys_emit_removal_for_the_known_generation() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start standalone cache");
        let writer = CacheDirectoryBackend::new(plugin.cache(), Duration::from_secs(2))
            .expect("linearizable cache");
        let reader = CacheDirectoryBackend::new(plugin.cache(), Duration::from_secs(2))
            .expect("linearizable cache");
        let id = Uuid::new_v4();
        let record = writer
            .test_register(
                test_instance("gear-a", id, "example.Service"),
                Duration::from_secs(10),
                Duration::from_secs(2),
            )
            .await
            .expect("register instance");
        reader
            .load_all(Duration::from_secs(2))
            .await
            .expect("load initial snapshot");
        writer
            .test_deregister("gear-a", id)
            .await
            .expect("deregister instance");

        let changes = reader
            .apply_cache_event(
                CacheEvent::Deleted {
                    key: CacheDirectoryBackend::instance_key("gear-a", id),
                },
                Duration::from_secs(2),
                &mut HashMap::new(),
            )
            .await
            .expect("apply deletion");
        assert!(matches!(
            changes.as_slice(),
            [DirectoryChange::Remove { gear, instance_id, generation }]
                if gear == "gear-a" && *instance_id == id && *generation == record.generation
        ));
        let key = ("gear-a".to_owned(), id);
        assert!(!reader.registrations.lock().await.contains_key(&key));
        plugin.stop().await;
    }

    #[tokio::test]
    async fn incomplete_successor_lease_does_not_tombstone_the_new_generation() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start standalone cache");
        let writer = CacheDirectoryBackend::new(plugin.cache(), Duration::from_secs(2))
            .expect("linearizable cache");
        let reader = CacheDirectoryBackend::new(plugin.cache(), Duration::from_secs(2))
            .expect("linearizable cache");
        let id = Uuid::new_v4();
        let record = writer
            .test_register(
                test_instance("gear-a", id, "example.Service"),
                Duration::from_secs(10),
                Duration::from_secs(2),
            )
            .await
            .expect("register instance");
        reader
            .load_all(Duration::from_secs(2))
            .await
            .expect("load initial snapshot");
        writer
            .test_deregister("gear-a", id)
            .await
            .expect("deregister instance");
        let lease = StoredLease {
            session_id: Uuid::nil(),
            lease_id: Uuid::nil(),
            generation: record.generation + 1,
            revision: 1,
            registration_revision: 1,
            registration_attempt: None,
            lease_expires_at_ms: to_millis(SystemTime::now() + Duration::from_secs(10))
                .expect("lease deadline"),
            reported_state: ReportedValue::Serving,
        };
        let key = CacheDirectoryBackend::lease_key("gear-a", id);
        writer
            .cache
            .put(PutRequest {
                key: &key,
                value: &CacheDirectoryBackend::encode(&lease).expect("encode lease"),
                ttl: Ttl::Indefinite,
            })
            .await
            .expect("write successor lease before its instance");

        let changes = reader
            .apply_cache_event(
                CacheEvent::Changed { key: key.clone() },
                Duration::from_secs(2),
                &mut HashMap::new(),
            )
            .await
            .expect("apply successor lease change");
        assert!(matches!(
            changes.as_slice(),
            [DirectoryChange::Remove { generation, .. }] if *generation == record.generation
        ));
        assert!(
            reader
                .apply_cache_event(
                    CacheEvent::Changed { key },
                    Duration::from_secs(2),
                    &mut HashMap::new()
                )
                .await
                .expect("reapply successor lease change")
                .is_empty(),
            "an unknown, incomplete generation must not be tombstoned"
        );
        plugin.stop().await;
    }

    #[tokio::test]
    async fn janitor_keeps_the_fresh_lease_of_an_in_flight_registration() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start standalone cache");
        let backend = CacheDirectoryBackend::new(plugin.cache(), Duration::from_secs(2))
            .expect("linearizable cache");
        let id = Uuid::new_v4();
        backend
            .test_register(
                test_instance("gear-a", id, "example.Service"),
                Duration::from_secs(10),
                Duration::from_secs(2),
            )
            .await
            .expect("register instance");

        // A registration writes the lease before the instance. Delete the
        // instance key while the fresh lease remains to reproduce that window.
        let instance_key = CacheDirectoryBackend::instance_key("gear-a", id);
        assert!(
            backend
                .cache
                .delete(&instance_key)
                .await
                .expect("delete instance key"),
            "the instance key must exist to delete"
        );

        backend
            .janitor(Duration::from_secs(2))
            .await
            .expect("run janitor");

        let lease_key = CacheDirectoryBackend::lease_key("gear-a", id);
        assert!(
            backend
                .get_entry(&lease_key)
                .await
                .expect("read lease")
                .is_some(),
            "the janitor must not reclaim the fresh lease of an in-flight registration"
        );
        plugin.stop().await;
    }

    #[tokio::test]
    async fn janitor_reclaims_an_expired_orphan_lease() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start standalone cache");
        let backend =
            CacheDirectoryBackend::new(plugin.cache(), Duration::ZERO).expect("linearizable cache");
        let id = Uuid::new_v4();
        // A genuinely abandoned lease: expired, with no instance. The in-flight
        // fence must not keep it from being reclaimed.
        let lease = StoredLease {
            session_id: Uuid::nil(),
            lease_id: Uuid::nil(),
            generation: 1,
            revision: 1,
            registration_revision: 1,
            registration_attempt: None,
            lease_expires_at_ms: to_millis(SystemTime::now() - Duration::from_secs(60))
                .expect("lease deadline"),
            reported_state: ReportedValue::Serving,
        };
        let lease_key = CacheDirectoryBackend::lease_key("gear-a", id);
        backend
            .cache
            .put(PutRequest {
                key: &lease_key,
                value: &CacheDirectoryBackend::encode(&lease).expect("encode lease"),
                ttl: Ttl::Indefinite,
            })
            .await
            .expect("write expired orphan lease");

        backend.janitor(Duration::ZERO).await.expect("run janitor");

        assert!(
            backend
                .get_entry(&lease_key)
                .await
                .expect("read lease")
                .is_none(),
            "an expired orphan lease must still be reclaimed"
        );
        plugin.stop().await;
    }

    #[tokio::test]
    async fn janitor_rechecks_only_owner_instances_and_stops_at_the_first_live_match() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start standalone cache");
        let grace = Duration::from_secs(2);
        let ttl = Duration::from_secs(60);
        let writer = CacheDirectoryBackend::new(plugin.cache(), grace).unwrap();
        let stale_claims = 12;

        for index in 0..stale_claims {
            let gear = format!("gear-{index}");
            let service = format!("example.Stale{index}");
            let id = Uuid::new_v4();
            writer
                .test_register(test_instance(&gear, id, &service), ttl, grace)
                .await
                .unwrap();
            // Leave a stale metadata key and stable claim with no lease.
            plugin
                .cache()
                .delete(&CacheDirectoryBackend::lease_key(&gear, id))
                .await
                .unwrap();
            // The gear name extends the stale owner's encoded prefix. It
            // must still be excluded by the separator in the owner scan.
            for _ in 0..4 {
                let unrelated =
                    Arc::new(GearInstance::new(format!("{gear}-other"), Uuid::new_v4()));
                writer.test_register(unrelated, ttl, grace).await.unwrap();
            }
        }

        let snapshot = writer.load_records(false).await.unwrap();
        let live_service = "example.Live";
        for _ in 0..4 {
            writer
                .test_register(
                    test_instance("live-owner", Uuid::new_v4(), live_service),
                    ttl,
                    grace,
                )
                .await
                .unwrap();
        }

        let counting = Arc::new(CountingCache::new(plugin.cache()));
        let cleaner = CacheDirectoryBackend::new(counting.clone(), grace).unwrap();
        cleaner
            .janitor_claims(&snapshot, grace, SystemTime::now())
            .await
            .unwrap();

        // One claim scan. Each claim uses one claim read, one owner-prefix
        // scan, one metadata read and one lease read, including the live
        // owner with four possible matches.
        assert_eq!(
            counting.reads.load(Ordering::SeqCst),
            1 + 4 * (stale_claims + 1)
        );
        for index in 0..stale_claims {
            assert_eq!(
                writer
                    .claim_owner(&format!("example.Stale{index}"))
                    .await
                    .unwrap(),
                None
            );
        }
        assert_eq!(
            writer.claim_owner(live_service).await.unwrap().as_deref(),
            Some("live-owner")
        );
        plugin.stop().await;
    }

    #[tokio::test]
    async fn janitor_preserves_a_claim_reassigned_before_its_cas() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start standalone cache");
        let grace = Duration::from_secs(2);
        let ttl = Duration::from_secs(60);
        let writer = CacheDirectoryBackend::new(plugin.cache(), grace).unwrap();
        let service = "example.Reassigned";
        let old_id = Uuid::new_v4();
        writer
            .test_register(test_instance("old-owner", old_id, service), ttl, grace)
            .await
            .unwrap();
        plugin
            .cache()
            .delete(&CacheDirectoryBackend::lease_key("old-owner", old_id))
            .await
            .unwrap();
        let snapshot = writer.load_records(false).await.unwrap();

        let key = CacheDirectoryBackend::claim_key(service);
        let gate = MutationGate::any_value(key.clone());
        let mut delayed = CountingCache::new(plugin.cache());
        delayed.gate = Some(Arc::clone(&gate));
        let cleaner = CacheDirectoryBackend::new(Arc::new(delayed), grace).unwrap();
        let cleanup = tokio::spawn(async move {
            cleaner
                .janitor_claims(&snapshot, grace, SystemTime::now())
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("janitor reached stale claim CAS");

        writer
            .test_register(
                test_instance("new-owner", Uuid::new_v4(), service),
                ttl,
                grace,
            )
            .await
            .unwrap();
        let replacement = writer.get_entry(&key).await.unwrap().unwrap();
        gate.resume.notify_one();
        cleanup.await.unwrap().unwrap();

        assert_eq!(writer.get_entry(&key).await.unwrap(), Some(replacement));
        assert_eq!(
            writer.claim_owner(service).await.unwrap().as_deref(),
            Some("new-owner")
        );
        plugin.stop().await;
    }

    #[tokio::test]
    async fn janitor_does_not_strip_a_live_owner_absent_from_a_stale_snapshot() {
        let plugin = StandaloneClusterPlugin::builder()
            .build_and_start()
            .expect("start standalone cache");
        let backend = CacheDirectoryBackend::new(plugin.cache(), Duration::from_secs(2))
            .expect("linearizable cache");
        let snapshot = backend.load_records(false).await.expect("take snapshot");
        let id = Uuid::new_v4();
        backend
            .test_register(
                test_instance("gear-a", id, "example.Service"),
                Duration::from_secs(10),
                Duration::from_secs(2),
            )
            .await
            .expect("register instance");

        // The snapshot predates the registration and omits the live owner.
        backend
            .janitor_claims(&snapshot, Duration::from_secs(2), SystemTime::now())
            .await
            .expect("reconcile claims against a stale snapshot");

        let claim_key = CacheDirectoryBackend::claim_key("example.Service");
        let entry = backend
            .get_entry(&claim_key)
            .await
            .expect("read claim")
            .expect("claim exists");
        let claim =
            CacheDirectoryBackend::decode::<StoredClaim>(&entry.value).expect("decode claim");
        assert!(
            matches!(claim, StoredClaim::Stable { owner } if owner == "gear-a"),
            "a stale snapshot must not strip the claim of a still-live owner"
        );
        plugin.stop().await;
    }
}
