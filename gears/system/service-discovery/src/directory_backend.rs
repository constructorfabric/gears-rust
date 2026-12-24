//! Persistence and replication contract ([`DirectoryBackend`]) shared by
//! service-discovery replicas, and the records and changes it exchanges.

use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use toolkit::directory::RegistrationLease;
use toolkit::runtime::{
    Endpoint, GearInstance, GrpcServiceNameConflict, ScopedContractPolicy, ScopedServiceDenied,
};
use uuid::Uuid;

#[cfg(test)]
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Change feed returned by [`DirectoryBackend::changes`].
pub type DirectoryChangeStream = std::pin::Pin<
    Box<dyn futures_util::Stream<Item = Result<DirectoryChange, DirectoryBackendError>> + Send>,
>;

/// Failure of a [`DirectoryBackend`] operation.
#[derive(Debug, thiserror::Error)]
pub enum DirectoryBackendError {
    /// The registration advertises a gRPC service name claimed by another
    /// gear. Returned to the caller as `FAILED_PRECONDITION` when the claim can
    /// be released, or `PERMISSION_DENIED` when the name is pinned.
    #[error(transparent)]
    Conflict(#[from] GrpcServiceNameConflict),
    /// The registration advertises a scoped gRPC service that its gear may not
    /// publish. Permanent. Returned to the caller as `PERMISSION_DENIED`.
    #[error(transparent)]
    NotPublisher(#[from] ScopedServiceDenied),
    /// The caller does not own the active registration, or replayed a spent session.
    #[cfg_attr(
        not(any(
            test,
            feature = "storage-k8s",
            feature = "storage-postgres",
            feature = "storage-redis"
        )),
        allow(dead_code, reason = "used by feature-gated cache storage")
    )]
    #[error("directory registration belongs to another lease")]
    LeaseConflict,
    /// A concurrent registration prevented this create from writing a lease.
    #[cfg_attr(
        not(any(
            test,
            feature = "storage-k8s",
            feature = "storage-postgres",
            feature = "storage-redis"
        )),
        allow(dead_code, reason = "used by feature-gated cache storage")
    )]
    #[error("directory registration is contended")]
    FreshLeaseContended,
    /// The session ID is invalid for a fresh registration.
    #[error(transparent)]
    InvalidSession(#[from] toolkit::directory::DirectoryInvalidArgument),
    /// The requested generation has conclusively disappeared.
    #[cfg_attr(
        not(any(
            test,
            feature = "storage-k8s",
            feature = "storage-postgres",
            feature = "storage-redis"
        )),
        allow(dead_code, reason = "used by feature-gated cache storage")
    )]
    #[error("directory registration has expired or been removed")]
    NotFound,
    /// The backend could not complete the operation. Logged, then returned
    /// to the caller as a generic "backend unavailable" error.
    #[cfg_attr(
        not(any(
            feature = "storage-k8s",
            feature = "storage-postgres",
            feature = "storage-redis"
        )),
        allow(dead_code, reason = "constructed by feature-gated cache storage")
    )]
    #[error("directory backend unavailable: {0:#}")]
    Unavailable(anyhow::Error),
}

/// Ownership supplied by the caller when registering.
#[derive(Clone, Copy)]
pub struct RegistrationRequest {
    /// Caller-generated identifier reused when retrying the same create.
    pub session_id: Uuid,
    /// Current ownership proof for a metadata update, absent on a create.
    pub lease: Option<RegistrationLease>,
}

impl RegistrationRequest {
    /// Decide whether a live lease is owned by this request. A request to
    /// create a session can only replay its original registration.
    #[cfg_attr(
        not(any(
            test,
            feature = "storage-k8s",
            feature = "storage-postgres",
            feature = "storage-redis"
        )),
        allow(dead_code, reason = "used by feature-gated cache storage")
    )]
    pub fn check_live(self, current: RegistrationLease) -> Result<(), DirectoryBackendError> {
        if self.session_id == current.session_id && self.lease.is_none_or(|lease| lease == current)
        {
            Ok(())
        } else {
            Err(DirectoryBackendError::LeaseConflict)
        }
    }
}

/// A complete instance record as stored by a [`DirectoryBackend`].
///
/// # Versioning
///
/// Replicas order the records of one `(gear, instance_id)` by
/// `(generation, revision)` and keep a tombstone for a removed generation, so
/// a backend MUST uphold both rules below:
///
/// - `generation` identifies one registration lifetime. It MUST strictly
///   increase each time the key is registered afresh — after
///   [`deregister`](DirectoryBackend::deregister), or once the previous lease
///   has lapsed past grace — and MUST never be reused for the key, even if
///   the store's own entry version restarts after a delete. A replica drops
///   every record at or below a removed generation, so a reused generation
///   is silently lost.
/// - `revision` MUST strictly increase with every write within one
///   generation. Revisions are compared only within a generation; a new
///   generation may restart them.
#[derive(Clone, Debug)]
pub struct DirectoryRecord {
    /// The registered instance.
    pub instance: Arc<GearInstance>,
    /// Identifier of the caller's create attempt.
    pub session_id: Uuid,
    /// Directory-generated identifier that distinguishes leases across store resets.
    pub lease_id: Uuid,
    /// Registration lifetime this record belongs to.
    pub generation: u64,
    /// Write counter within [`generation`](Self::generation).
    pub revision: u64,
    /// Revision of the registration metadata associated with this update.
    pub registration_revision: u64,
    /// When the registration's lease expires unless renewed.
    pub lease_expires_at: SystemTime,
    /// Claim observations for shared-store registrations, including hidden services.
    pub claims: Arc<HashMap<String, ServiceClaim>>,
}

/// An advertised endpoint and the claim observation used to project it.
#[derive(Clone, Debug)]
pub struct ServiceClaim {
    /// Endpoint advertised by the registration, retained while the service is hidden.
    pub(crate) endpoint: Endpoint,
    /// Version of the retained claim key, or zero when the key was absent.
    pub(crate) version: u64,
    /// Whether the observed claim [admits](ClaimOwner::admits) the registration's gear.
    pub(crate) visible: bool,
}

/// The settled ownership of a gRPC service name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    not(any(
        test,
        feature = "storage-k8s",
        feature = "storage-postgres",
        feature = "storage-redis"
    )),
    allow(dead_code, reason = "shared backends observe claims")
)]
pub enum ClaimOwner {
    /// No settled owner: the claim is absent, vacant or being reserved.
    #[default]
    Unclaimed,
    /// One gear owns the name.
    Gear(String),
    /// Every publisher in the scoped-contract policy may advertise the name.
    Shared,
}

impl ClaimOwner {
    /// Whether this claim lets `gear` advertise `service`. A replica whose
    /// policy does not list the gear hides a shared service. An exclusive claim
    /// is reported as stored; the read model separately rejects an owner that
    /// the policy or a pin excludes.
    pub fn admits(&self, service: &str, gear: &str, policy: &ScopedContractPolicy) -> bool {
        match self {
            Self::Unclaimed => false,
            Self::Gear(owner) => owner == gear,
            Self::Shared => policy.allows_service(service, gear),
        }
    }
}

impl DirectoryRecord {
    /// Return the ownership proof required to mutate this registration.
    pub fn owner(&self) -> RegistrationLease {
        RegistrationLease {
            session_id: self.session_id,
            generation: self.generation,
            lease_id: self.lease_id,
        }
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(
    not(any(
        test,
        feature = "storage-k8s",
        feature = "storage-postgres",
        feature = "storage-redis"
    )),
    allow(dead_code, reason = "shared backends emit changes")
)]
/// A change published on the [`DirectoryBackend::changes`] feed.
pub enum DirectoryChange {
    /// A record was registered or re-registered.
    Upsert(DirectoryRecord),
    /// A record's lease was renewed by a heartbeat.
    Renew(DirectoryRecord),
    /// The settled ownership of a gRPC service was observed.
    Claim {
        /// The advertised service name.
        service: String,
        /// The version of the retained claim key.
        version: u64,
        /// Who may advertise the service.
        owner: ClaimOwner,
    },
    /// A registration was deregistered.
    Remove {
        /// Gear the removed instance belongs to.
        gear: String,
        /// Identifier of the removed instance.
        instance_id: Uuid,
        /// Generation of the removed registration.
        generation: u64,
    },
}

/// Persistence and replication contract owned by the service-discovery gear.
///
/// The backend is the authority for a registration's content, gRPC
/// service-name claims and versions; every replica keeps a local read model
/// and orders what it applies by [`DirectoryRecord`] versions. Each write
/// below MUST be atomic with respect to every other write to the same
/// `(gear, instance_id)`. Service-name ownership is coordinated with
/// per-name compare-and-swap reservations: records are not advertised until
/// all claims are secured and revalidated, and readers expose a service only
/// when its current claim [admits](ClaimOwner::admits) that record's gear. A
/// crash may leave an orphan claim, which the backend janitor reclaims after
/// confirming no live record backs it.
///
/// A service in the [`ScopedContractPolicy`] has a shared claim instead of one
/// owner. Its configured publishers do not conflict with each other. An
/// exclusive claim and a shared one still exclude each other.
#[async_trait]
pub trait DirectoryBackend: Send + Sync {
    /// Whether this backend can currently trust its deadline clock.
    fn deadline_clock_trusted(&self) -> bool {
        true
    }

    /// Register or re-register `instance`. Implementations MUST:
    ///
    /// 1. **Discard a lapsed record.** A stored record whose lease expired
    ///    `grace` or more ago is treated as absent.
    /// 2. **Merge partial registrations.** One process registers an instance
    ///    from two places (the gRPC hub with its services, the host with its
    ///    REST endpoint and `OpenAPI` hash), each writing only its own half.
    ///    An absent `control`, `rest_endpoint`, `openapi_spec_hash` or
    ///    `reported_state`, and an empty `grpc_services` or `labels`, keep the
    ///    stored value; `version` is always replaced. A new record without
    ///    `reported_state` stores `Starting`. Replacing instead of merging
    ///    makes the two halves overwrite each other.
    /// 3. **Enforce first-registration gRPC service-name claims.** If any
    ///    record of a *different* gear still holds an authoritative lease
    ///    and advertises one of the merged record's gRPC service names, write
    ///    nothing and return [`DirectoryBackendError::Conflict`] with
    ///    `recoverable: true`. Reserve each new name with an atomic per-key
    ///    compare-and-swap, then write the record and revalidate every claim
    ///    before reporting success. Readers filter services against current
    ///    claims, so competing registrations cannot both advertise a name.
    ///    On conflict, release only reservations acquired by this call.
    ///    For a scoped service, refuse a gear that is not one of its
    ///    publishers with [`DirectoryBackendError::NotPublisher`], and admit
    ///    the others together.
    /// 4. **Assign versions** per [`DirectoryRecord`]: keep the stored
    ///    generation for a live record, start a new one otherwise, and bump
    ///    the revision.
    /// 5. Set `lease_expires_at` to now + `ttl`, and publish the stored
    ///    record as [`DirectoryChange::Upsert`].
    ///
    /// Returns the stored record.
    async fn register(
        &self,
        instance: Arc<GearInstance>,
        request: RegistrationRequest,
        ttl: Duration,
        grace: Duration,
    ) -> Result<DirectoryRecord, DirectoryBackendError>;

    /// Renew the lease and update reported state atomically for one live
    /// registration. Implementations must not split this into separate writes.
    /// Returns `None`, writing nothing, when no record exists or its lease
    /// lapsed `grace` or more ago. Otherwise keeps every other field and the
    /// generation, bumps the revision, sets the lease to now + `ttl`, and
    /// publishes [`DirectoryChange::Renew`].
    async fn heartbeat(
        &self,
        gear: &str,
        instance_id: Uuid,
        lease: RegistrationLease,
        reported: toolkit::runtime::ReportedState,
        ttl: Duration,
        grace: Duration,
    ) -> Result<Option<DirectoryRecord>, DirectoryBackendError>;

    /// Recover claim-filtered metadata after renewing an instance whose
    /// generation or metadata revision is missing from the local read model.
    async fn recover_renewal(
        &self,
        record: DirectoryRecord,
    ) -> Result<Option<DirectoryRecord>, DirectoryBackendError> {
        Ok(Some(record))
    }

    /// Remove the record, publishing [`DirectoryChange::Remove`] with its
    /// generation. Returns the removed record, if one was present.
    async fn deregister(
        &self,
        gear: &str,
        instance_id: Uuid,
        lease: RegistrationLease,
    ) -> Result<Option<DirectoryRecord>, DirectoryBackendError>;

    /// Load authoritative records, including leases retained pending closure.
    /// The local read model hides lapsed leases using their absolute deadline.
    ///
    /// The result MUST reflect at least every change committed before this
    /// call. It need not be a point-in-time snapshot: the caller subscribes
    /// through [`changes`](Self::changes) first and orders the snapshot and
    /// the feed by record version. Shared backends also return claim versions
    /// for hidden advertisements so a later claim can update visibility
    /// independently of lease renewal.
    async fn load_all(
        &self,
        grace: Duration,
    ) -> Result<Vec<DirectoryRecord>, DirectoryBackendError>;

    /// Reclaim orphaned cache keys and service-name claims. Backends without
    /// shared storage have nothing to sweep.
    async fn janitor(&self, _grace: Duration) -> Result<(), DirectoryBackendError> {
        Ok(())
    }

    /// Subscribe to changes. The subscription MUST be established before the
    /// returned future resolves, so it delivers every change committed after
    /// that point. Changes to one `(gear, instance_id)` MUST be delivered in
    /// commit order; changes to different keys may interleave. The feed may
    /// repeat a change the caller already holds; the caller de-duplicates by
    /// version. If the backend cannot deliver a change (for example, the
    /// subscriber lagged), it MUST yield an error rather than skip it; the
    /// caller then resubscribes and reloads.
    async fn changes(&self) -> Result<DirectoryChangeStream, DirectoryBackendError>;

    #[cfg(test)]
    async fn test_owner(&self, gear: &str, id: Uuid, grace: Duration) -> Option<RegistrationLease> {
        self.load_all(grace)
            .await
            .ok()?
            .into_iter()
            .find(|record| record.instance.gear == gear && record.instance.instance_id == id)
            .map(|record| record.owner())
    }

    #[cfg(test)]
    async fn test_register(
        &self,
        instance: Arc<GearInstance>,
        ttl: Duration,
        grace: Duration,
    ) -> Result<DirectoryRecord, DirectoryBackendError> {
        let lease = self
            .test_owner(&instance.gear, instance.instance_id, grace)
            .await;
        let session_id = lease.map_or_else(Uuid::now_v7, |lease| lease.session_id);
        self.register(
            instance,
            RegistrationRequest { session_id, lease },
            ttl,
            grace,
        )
        .await
    }

    #[cfg(test)]
    async fn test_heartbeat(
        &self,
        gear: &str,
        id: Uuid,
        reported: toolkit::runtime::ReportedState,
        ttl: Duration,
        grace: Duration,
    ) -> Result<Option<DirectoryRecord>, DirectoryBackendError> {
        let Some(lease) = self.test_owner(gear, id, grace).await else {
            return Ok(None);
        };
        self.heartbeat(gear, id, lease, reported, ttl, grace).await
    }

    #[cfg(test)]
    async fn test_deregister(
        &self,
        gear: &str,
        id: Uuid,
    ) -> Result<Option<DirectoryRecord>, DirectoryBackendError> {
        let Some(lease) = self.test_owner(gear, id, Duration::ZERO).await else {
            return Ok(None);
        };
        self.deregister(gear, id, lease).await
    }
}

#[cfg(test)]
const CHANGE_FEED_CAPACITY: usize = 256;

#[cfg(test)]
#[derive(Default)]
struct State {
    records: HashMap<(String, Uuid), DirectoryRecord>,
    generations: HashMap<(String, Uuid), u64>,
    sessions: HashMap<(String, Uuid, Uuid), SystemTime>,
    owners: HashMap<(String, Uuid), RegistrationLease>,
    revision: u64,
}

#[cfg(test)]
impl State {
    fn store(
        &mut self,
        key: (String, Uuid),
        instance: GearInstance,
        generation: u64,
        registration_revision: Option<u64>,
        lease_expires_at: SystemTime,
    ) -> DirectoryRecord {
        self.revision += 1;
        let owner = self.owners[&key];
        let record = DirectoryRecord {
            instance: Arc::new(instance),
            session_id: owner.session_id,
            lease_id: owner.lease_id,
            generation,
            revision: self.revision,
            registration_revision: registration_revision.unwrap_or(self.revision),
            lease_expires_at,
            claims: Arc::default(),
        };
        self.records.insert(key, record.clone());
        record
    }
}

#[cfg(test)]
/// Deterministic in-memory backend for service-discovery replica tests.
#[derive(Clone)]
pub struct MemoryDirectoryBackend {
    state: Arc<Mutex<State>>,
    changes: tokio::sync::broadcast::Sender<DirectoryChange>,
    scoped: Arc<ScopedContractPolicy>,
}

#[cfg(test)]
impl Default for MemoryDirectoryBackend {
    fn default() -> Self {
        let (changes, _) = tokio::sync::broadcast::channel(CHANGE_FEED_CAPACITY);
        Self {
            state: Arc::new(Mutex::new(State::default())),
            changes,
            scoped: Arc::default(),
        }
    }
}

#[cfg(test)]
impl MemoryDirectoryBackend {
    pub fn with_scoped_contracts(mut self, policy: Arc<ScopedContractPolicy>) -> Self {
        self.scoped = policy;
        self
    }

    pub fn set_lease_age(&self, gear: &str, instance_id: Uuid, age: Duration) {
        if let Some(record) = self.lock().records.get_mut(&(gear.to_owned(), instance_id)) {
            record.lease_expires_at = SystemTime::now() - age;
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn publish(&self, change: DirectoryChange) {
        if self.changes.send(change).is_err() {
            tracing::trace!("directory change published with no subscribers");
        }
    }

    fn merge(existing: Option<&GearInstance>, incoming: &GearInstance) -> GearInstance {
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
        merged.version = incoming.version.clone();
        merged.rest_endpoint = incoming
            .rest_endpoint
            .clone()
            .or_else(|| existing.and_then(|instance| instance.rest_endpoint.clone()));
        merged.openapi_spec_hash = incoming
            .openapi_spec_hash
            .clone()
            .or_else(|| existing.and_then(|instance| instance.openapi_spec_hash.clone()));
        merged.labels = if incoming.labels.is_empty() {
            existing.map_or_else(Default::default, |instance| instance.labels.clone())
        } else {
            incoming.labels.clone()
        };
        merged.reported_state = incoming
            .reported_state
            .or_else(|| existing.and_then(|instance| instance.reported_state));
        merged
    }

    fn check_claims(
        &self,
        records: &HashMap<(String, Uuid), DirectoryRecord>,
        record: &GearInstance,
        grace: Duration,
    ) -> Result<(), DirectoryBackendError> {
        for name in record.grpc_services.keys() {
            self.scoped.check_service(name, &record.gear)?;
        }
        let now = SystemTime::now();
        for entry in records.values().filter(|entry| {
            entry.instance.gear != record.gear && entry.lease_expires_at + grace > now
        }) {
            let other = &entry.instance;
            if let Some(name) = record.grpc_services.keys().find(|name| {
                other.grpc_services.contains_key(*name)
                    && !self.scoped.allows_service(name, &other.gear)
            }) {
                return Err(GrpcServiceNameConflict {
                    service_name: name.clone(),
                    owner: other.gear.clone(),
                    recoverable: true,
                }
                .into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[async_trait]
impl DirectoryBackend for MemoryDirectoryBackend {
    async fn register(
        &self,
        instance: Arc<GearInstance>,
        request: RegistrationRequest,
        ttl: Duration,
        grace: Duration,
    ) -> Result<DirectoryRecord, DirectoryBackendError> {
        let key = (instance.gear.clone(), instance.instance_id);
        let mut state = self.lock();
        let now = SystemTime::now();
        if state
            .records
            .get(&key)
            .is_some_and(|record| record.lease_expires_at + grace <= now)
        {
            state.records.remove(&key);
        }
        state.sessions.retain(|_, deadline| *deadline > now);
        let existing = state.records.get(&key);
        let session = (key.0.clone(), key.1, request.session_id);
        let mut session_deadline = None;
        if let Some(record) = existing {
            request.check_live(state.owners[&key])?;
            if request.lease.is_none() {
                return Ok(record.clone());
            }
        } else {
            if request.lease.is_some() {
                return Err(DirectoryBackendError::NotFound);
            }
            session_deadline = Some(
                match cf_system_sdks::directory::registration_session_expires_at(
                    request.session_id,
                    now,
                ) {
                    Ok(deadline) => deadline,
                    Err(error)
                        if error
                            .is::<cf_system_sdks::directory::DirectoryExpiredRegistrationSession>(
                            ) =>
                    {
                        return Err(DirectoryBackendError::NotFound);
                    }
                    Err(error) => {
                        return Err(DirectoryBackendError::InvalidSession(
                            error.downcast().unwrap_or_else(|_| {
                                toolkit::directory::DirectoryInvalidArgument::new(
                                    "invalid registration session",
                                )
                            }),
                        ));
                    }
                },
            );
            if state.sessions.contains_key(&session) {
                return Err(DirectoryBackendError::NotFound);
            }
        }
        let merged = Self::merge(existing.map(|record| record.instance.as_ref()), &instance);
        let reported = merged
            .reported_state
            .or_else(|| existing.and_then(|record| record.instance.reported_state))
            .unwrap_or_default();
        let merged = merged.with_reported_state(reported);
        self.check_claims(&state.records, &merged, grace)?;
        let generation = if let Some(record) = state.records.get(&key) {
            record.generation
        } else {
            let generation = state.generations.get(&key).copied().unwrap_or(0) + 1;
            state.generations.insert(key.clone(), generation);
            if let Some(deadline) = session_deadline {
                state.sessions.insert(session, deadline);
            }
            state.owners.insert(
                key.clone(),
                RegistrationLease {
                    session_id: request.session_id,
                    lease_id: Uuid::new_v4(),
                    generation,
                },
            );
            generation
        };
        let record = state.store(key, merged, generation, None, SystemTime::now() + ttl);
        self.publish(DirectoryChange::Upsert(record.clone()));
        Ok(record)
    }

    async fn heartbeat(
        &self,
        gear: &str,
        instance_id: Uuid,
        lease: RegistrationLease,
        reported: toolkit::runtime::ReportedState,
        ttl: Duration,
        grace: Duration,
    ) -> Result<Option<DirectoryRecord>, DirectoryBackendError> {
        let key = (gear.to_owned(), instance_id);
        let mut state = self.lock();
        let Some(existing) = state.records.get(&key) else {
            return Ok(None);
        };
        if state.owners[&key] != lease {
            return Err(DirectoryBackendError::LeaseConflict);
        }
        if existing.lease_expires_at + grace <= SystemTime::now() {
            return Ok(None);
        }
        let generation = existing.generation;
        let registration_revision = existing.registration_revision;
        // Heartbeat only updates reported state and lease; preserve all existing metadata
        // by merging with an empty incoming instance (None).
        let instance = Self::merge(
            Some(&existing.instance),
            &GearInstance::new(gear.to_owned(), instance_id),
        )
        .with_reported_state(reported);
        let record = state.store(
            key,
            instance,
            generation,
            Some(registration_revision),
            SystemTime::now() + ttl,
        );
        self.publish(DirectoryChange::Renew(record.clone()));
        Ok(Some(record))
    }

    async fn deregister(
        &self,
        gear: &str,
        instance_id: Uuid,
        lease: RegistrationLease,
    ) -> Result<Option<DirectoryRecord>, DirectoryBackendError> {
        let mut state = self.lock();
        let key = (gear.to_owned(), instance_id);
        if state.records.contains_key(&key) && state.owners[&key] != lease {
            return Err(DirectoryBackendError::LeaseConflict);
        }
        let removed = state.records.remove(&key);
        if let Some(record) = &removed {
            self.publish(DirectoryChange::Remove {
                gear: gear.to_owned(),
                instance_id,
                generation: record.generation,
            });
        }
        Ok(removed)
    }

    async fn load_all(
        &self,
        grace: Duration,
    ) -> Result<Vec<DirectoryRecord>, DirectoryBackendError> {
        let now = SystemTime::now();
        Ok(self
            .lock()
            .records
            .values()
            .filter(|record| record.lease_expires_at + grace > now)
            .cloned()
            .collect())
    }

    async fn changes(&self) -> Result<DirectoryChangeStream, DirectoryBackendError> {
        let receiver = self.changes.subscribe();
        Ok(Box::pin(futures_util::stream::unfold(
            receiver,
            |mut receiver| async move {
                match receiver.recv().await {
                    Ok(change) => Some((Ok(change), receiver)),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(count)) => Some((
                        Err(DirectoryBackendError::Unavailable(anyhow::anyhow!(
                            "directory change feed lagged by {count} changes"
                        ))),
                        receiver,
                    )),
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => None,
                }
            },
        )))
    }
}
