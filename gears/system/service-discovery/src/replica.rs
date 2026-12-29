//! Applies [`DirectoryBackend`](crate::directory_backend::DirectoryBackend)
//! records to the local [`GearManager`] read model in backend version order.

use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Instant, SystemTime};
use toolkit::directory::RegistrationLease;
use toolkit::runtime::{GearInstance, GearManager, GrpcServiceClaimError, ScopedContractPolicy};
use uuid::Uuid;

use crate::directory_backend::{ClaimOwner, DirectoryRecord, ServiceClaim};

type Key = (String, Uuid);

/// The backend version last applied for one instance, or the tombstone of
/// its removed generation.
#[derive(Debug)]
struct Version {
    generation: u64,
    owner: Option<RegistrationLease>,
    revision: u64,
    registration_revision: u64,
    lease_expires_at: SystemTime,
    claims: Arc<HashMap<String, ServiceClaim>>,
    /// The accepted projection, or `None` for a tombstone that fences all
    /// records at or below `generation`.
    projection: Option<Arc<GearInstance>>,
    /// When the projection was applied locally (`None` for a snapshot).
    /// A snapshot scan started earlier cannot override it.
    written_at: Option<Instant>,
    /// Last change, for eviction.
    updated_at: Instant,
}

#[derive(PartialEq, Eq)]
enum FullRecordMerge {
    Stale,
    ClaimOnly,
    Record,
}

impl Version {
    fn applied(record: &DirectoryRecord, written_at: Option<Instant>, now: Instant) -> Self {
        Self {
            generation: record.generation,
            owner: Some(record.owner()),
            revision: record.revision,
            registration_revision: record.registration_revision,
            lease_expires_at: record.lease_expires_at,
            claims: Arc::clone(&record.claims),
            projection: Some(Arc::clone(&record.instance)),
            written_at,
            updated_at: now,
        }
    }

    fn conflicts_with_owner(&self, record: &DirectoryRecord) -> bool {
        record.generation == self.generation
            && self.owner.is_some_and(|owner| owner != record.owner())
    }

    fn fences_generation(&self, record: &DirectoryRecord) -> bool {
        record.generation < self.generation
            || (record.generation == self.generation && self.projection.is_none())
    }

    /// Registration metadata, leases and claim observations advance independently.
    fn merge_full_record(&self, record: &mut DirectoryRecord) -> FullRecordMerge {
        if record.generation != self.generation {
            return if record.generation > self.generation {
                FullRecordMerge::Record
            } else {
                FullRecordMerge::Stale
            };
        }
        let Some(projection) = &self.projection else {
            return FullRecordMerge::Stale;
        };

        let newer_claim = record.claims.iter().any(|(service, claim)| {
            self.claims
                .get(service)
                .is_some_and(|held| claim.version > held.version)
        });
        let older_registration = record.registration_revision < self.registration_revision;
        let older_lease = record.revision < self.revision;
        let claim_only = newer_claim
            && record.registration_revision <= self.registration_revision
            && record.revision <= self.revision;
        if !newer_claim
            && ((older_registration && record.revision <= self.revision)
                || (older_lease && record.registration_revision <= self.registration_revision))
        {
            return FullRecordMerge::Stale;
        }

        let mut other_claims = Arc::clone(&self.claims);
        if older_registration {
            let reported_state = record.instance.reported_state;
            record.instance = Arc::clone(projection);
            Arc::make_mut(&mut record.instance).reported_state = reported_state;
            record.registration_revision = self.registration_revision;
            std::mem::swap(&mut record.claims, &mut other_claims);
        }

        for (service, other) in other_claims.iter() {
            apply_claim_to_projection(
                service,
                other.version,
                other.visible,
                &mut record.instance,
                &mut record.claims,
            );
        }

        if older_lease {
            Arc::make_mut(&mut record.instance).reported_state = projection.reported_state;
            record.revision = self.revision;
            record.lease_expires_at = self.lease_expires_at;
        }
        if claim_only {
            FullRecordMerge::ClaimOnly
        } else {
            FullRecordMerge::Record
        }
    }

    fn tombstone(generation: u64, now: Instant) -> Self {
        Self {
            generation,
            owner: None,
            revision: 0,
            registration_revision: 0,
            lease_expires_at: SystemTime::UNIX_EPOCH,
            claims: Arc::default(),
            projection: None,
            written_at: None,
            updated_at: now,
        }
    }
}

/// The [`GearManager`] read model plus the backend versions that order the
/// write-through results, feed changes and snapshots applied to it. Each
/// update compares versions and touches the manager under one lock, so a
/// delayed or duplicated record never overwrites newer state.
///
/// Tombstones are evicted after `ttl + grace` untouched: any record they could
/// still fence has a lease lapsed past grace, which
/// [`GearManager::upsert_record`] stores as unobservable.
pub struct DirectoryReplica {
    manager: Arc<GearManager>,
    state: Mutex<ReplicaState>,
}

#[derive(Default)]
struct ReplicaState {
    versions: HashMap<Key, Version>,
    claims: HashMap<String, ClaimObservation>,
}

struct ClaimObservation {
    version: u64,
    owner: ClaimOwner,
}

impl ClaimObservation {
    fn apply(
        &self,
        service: &str,
        policy: &ScopedContractPolicy,
        instance: &mut Arc<GearInstance>,
        claims: &mut Arc<HashMap<String, ServiceClaim>>,
    ) {
        let visible = self.owner.admits(service, &instance.gear, policy);
        apply_claim_to_projection(service, self.version, visible, instance, claims);
    }
}

fn apply_claim_to_projection(
    service: &str,
    version: u64,
    visible: bool,
    instance: &mut Arc<GearInstance>,
    claims: &mut Arc<HashMap<String, ServiceClaim>>,
) {
    if claims
        .get(service)
        .is_none_or(|claim| claim.version >= version)
    {
        return;
    }
    if let Some(claim) = Arc::make_mut(claims).get_mut(service) {
        if claim.visible != visible {
            let services = &mut Arc::make_mut(instance).grpc_services;
            if visible {
                services.insert(service.to_owned(), claim.endpoint.clone());
            } else {
                services.remove(service);
            }
        }
        claim.version = version;
        claim.visible = visible;
    }
}

impl DirectoryReplica {
    /// Create a replica over `manager` with no versions recorded yet.
    pub fn new(manager: Arc<GearManager>) -> Self {
        Self {
            manager,
            state: Mutex::default(),
        }
    }

    /// The [`GearManager`] read model this replica updates.
    pub fn manager(&self) -> &Arc<GearManager> {
        &self.manager
    }

    /// Apply the record returned by this replica's own write through the
    /// backend. A newer version or a confirmed removal
    /// fences delayed writes for the generation.
    ///
    /// # Errors
    /// Returns [`GrpcServiceClaimError`] if the record advertises a gRPC
    /// service name that the configuration reserves for other gears; nothing
    /// is applied.
    pub fn apply_write(&self, record: DirectoryRecord) -> Result<(), GrpcServiceClaimError> {
        self.apply(record, false).map(|_| ())
    }

    /// Apply a record delivered by the backend change feed. Dropped if a
    /// newer version is held or its generation was removed.
    ///
    /// # Errors
    /// Returns [`GrpcServiceClaimError`] if the record advertises a gRPC
    /// service name that the configuration reserves for other gears; nothing
    /// is applied.
    pub fn apply_change(&self, record: DirectoryRecord) -> Result<(), GrpcServiceClaimError> {
        self.apply(record, false).map(|_| ())
    }

    /// Apply a heartbeat without replacing metadata from a registration or
    /// claim refresh already applied for this generation.
    ///
    /// Returns `false` when the caller must load claim-filtered metadata
    /// because the read model lacks this generation or metadata revision.
    ///
    /// # Errors
    /// Returns [`GrpcServiceClaimError`] if the record violates the configured
    /// gRPC service ownership.
    pub fn apply_renewal(&self, record: DirectoryRecord) -> Result<bool, GrpcServiceClaimError> {
        self.apply(record, true)
    }

    fn apply(
        &self,
        mut record: DirectoryRecord,
        renewal: bool,
    ) -> Result<bool, GrpcServiceClaimError> {
        let key = (record.instance.gear.clone(), record.instance.instance_id);
        let mut state = self.state.lock();
        let versions = &mut state.versions;
        if versions
            .get(&key)
            .is_some_and(|held| held.conflicts_with_owner(&record))
        {
            // A standalone store reset also restarts its Directory replica.
            // If an inconsistent backend hands a running replica two lease
            // IDs for one generation, hide both instead of merging them.
            versions.insert(
                key.clone(),
                Version::tombstone(record.generation, Instant::now()),
            );
            self.manager.deregister(&key.0, key.1);
            return Ok(true);
        }
        if versions
            .get(&key)
            .is_some_and(|held| held.fences_generation(&record))
        {
            return Ok(true);
        }
        let merge = if renewal {
            if versions.get(&key).is_some_and(|held| {
                record.generation == held.generation
                    && (record.registration_revision < held.registration_revision
                        || (record.registration_revision == held.registration_revision
                            && record.revision < held.revision))
            }) {
                return Ok(true);
            }
            let Some((held, current)) = versions
                .get(&key)
                .filter(|held| {
                    held.generation == record.generation
                        && held.registration_revision == record.registration_revision
                })
                .and_then(|held| held.projection.as_ref().map(|current| (held, current)))
            else {
                return Ok(false);
            };
            record.claims = Arc::clone(&held.claims);
            let reported = record.instance.reported_state.unwrap_or_default();
            record.instance = Arc::new((**current).clone().with_reported_state(reported));
            FullRecordMerge::Record
        } else {
            self.refresh_claims(&state.claims, &mut record);
            state
                .versions
                .get(&key)
                .map_or(FullRecordMerge::Record, |held| {
                    held.merge_full_record(&mut record)
                })
        };
        if merge == FullRecordMerge::Stale {
            return Ok(true);
        }
        self.manager
            .upsert_record(Arc::clone(&record.instance), record.lease_expires_at)?;
        let now = Instant::now();
        let written_at = if merge == FullRecordMerge::ClaimOnly {
            // The merged lease and registration were already known before this
            // claim observation, so it cannot fence a concurrent snapshot.
            state.versions.get(&key).and_then(|held| held.written_at)
        } else {
            Some(now)
        };
        let version = Version::applied(&record, written_at, now);
        state.versions.insert(key, version);
        Ok(true)
    }

    /// Apply a claim observed by the feed independently of the lease revision.
    pub fn apply_claim(
        &self,
        service: String,
        version: u64,
        owner: ClaimOwner,
    ) -> Result<(), GrpcServiceClaimError> {
        let policy = self.manager.scoped_contracts();
        let mut state = self.state.lock();
        if state
            .claims
            .get(&service)
            .is_some_and(|held| held.version >= version)
        {
            return Ok(());
        }
        let claim = ClaimObservation { version, owner };
        let mut result = Ok(());
        for held in state.versions.values_mut() {
            let Some(current) = &held.projection else {
                continue;
            };
            let visible = claim.owner.admits(&service, &current.gear, &policy);
            // The service-level observation already fences unchanged projections.
            if held
                .claims
                .get(&service)
                .is_none_or(|previous| previous.version >= version || previous.visible == visible)
            {
                continue;
            }
            let mut projected = Arc::clone(current);
            let mut claims = Arc::clone(&held.claims);
            claim.apply(&service, &policy, &mut projected, &mut claims);
            if let Err(error) = self
                .manager
                .upsert_record(Arc::clone(&projected), held.lease_expires_at)
            {
                result = Err(error);
                continue;
            }
            held.projection = Some(projected);
            held.claims = claims;
        }
        state.claims.insert(service, claim);
        result
    }

    fn refresh_claims(
        &self,
        claims: &HashMap<String, ClaimObservation>,
        record: &mut DirectoryRecord,
    ) {
        let policy = self.manager.scoped_contracts();
        let observed = Arc::clone(&record.claims);
        for service in observed.keys() {
            if let Some(claim) = claims.get(service) {
                claim.apply(service, &policy, &mut record.instance, &mut record.claims);
            }
        }
    }

    /// Remove `generation` of an instance, as reported by the feed or by this
    /// replica's own deregistration. A delayed removal of an older generation
    /// leaves a newer registration in place.
    pub fn apply_removal(&self, gear: &str, instance_id: Uuid, generation: u64) {
        let key = (gear.to_owned(), instance_id);
        let mut state = self.state.lock();
        let versions = &mut state.versions;
        let applied = match versions.get(&key) {
            Some(held) if held.generation > generation => return,
            Some(held) => held.projection.is_some(),
            None => false,
        };
        versions.insert(key, Version::tombstone(generation, Instant::now()));
        if applied {
            self.manager.deregister(gear, instance_id);
        }
    }

    /// Replace the read model with a backend snapshot whose scan started at
    /// `started`.
    ///
    /// A snapshot record is skipped when the replica holds a newer version or
    /// applied a write-through or feed record after the scan began, since the
    /// scan may predate that write. A local instance missing from the
    /// snapshot is removed and tombstoned unless it was written after the
    /// scan began. Records that violate the configured gRPC service ownership
    /// are skipped and treated as missing.
    pub fn replace_snapshot(&self, records: Vec<DirectoryRecord>, started: Instant) {
        let mut state = self.state.lock();
        let ReplicaState { versions, claims } = &mut *state;
        let written_since_scan = |held: &Version| held.written_at.is_some_and(|at| at >= started);

        let mut accepted = Vec::with_capacity(records.len());
        let mut retained: HashSet<Key> = HashSet::new();
        for mut record in records {
            self.refresh_claims(claims, &mut record);
            let key = (record.instance.gear.clone(), record.instance.instance_id);
            if versions
                .get(&key)
                .is_some_and(|held| !written_since_scan(held) && held.conflicts_with_owner(&record))
            {
                continue;
            }
            if versions.get(&key).is_some_and(|held| {
                written_since_scan(held)
                    || held.merge_full_record(&mut record) == FullRecordMerge::Stale
            }) {
                retained.insert(key);
            } else {
                accepted.push(record);
            }
        }
        for (key, held) in versions.iter() {
            if written_since_scan(held) {
                retained.insert(key.clone());
            }
        }

        let rejected: HashSet<Key> = self
            .manager
            .replace_all(
                accepted
                    .iter()
                    .map(|record| (Arc::clone(&record.instance), record.lease_expires_at))
                    .collect(),
                |gear, instance_id| retained.contains(&(gear.to_owned(), instance_id)),
            )
            .into_iter()
            .collect();

        let now = Instant::now();
        let mut loaded = HashSet::with_capacity(accepted.len());
        for record in &accepted {
            let key = (record.instance.gear.clone(), record.instance.instance_id);
            if !rejected.contains(&key) {
                versions.insert(key.clone(), Version::applied(record, None, now));
                loaded.insert(key);
            }
        }
        for (key, held) in versions.iter_mut() {
            if held.projection.is_some() && !loaded.contains(key) && !retained.contains(key) {
                *held = Version::tombstone(held.generation, now);
            }
        }
    }

    /// Garbage-collect the read model and the version map: sweep records
    /// whose lease lapsed past grace and evict entries untouched for
    /// `ttl + grace`. Local expiry retains the last projection so a proven
    /// timely renewal can restore it.
    pub fn sweep(&self, now: Instant) {
        let mut state = self.state.lock();
        let versions = &mut state.versions;
        for key in self.manager.sweep_expired(now) {
            if let Some(held) = versions.get_mut(&key)
                && held.projection.is_some()
            {
                held.updated_at = now;
            }
        }
        let retention = self.manager.lease_ttl() + self.manager.lease_grace();
        versions.retain(|_, held| now.saturating_duration_since(held.updated_at) <= retention);
    }

    #[cfg(test)]
    pub(crate) fn held_lease_expires_at(&self, gear: &str, id: Uuid) -> SystemTime {
        self.state.lock().versions[&(gear.to_owned(), id)].lease_expires_at
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.state.lock().versions.len()
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};
    use toolkit::runtime::{Endpoint, GearInstance, InstanceState, ReportedState};

    fn record(gear: &str, id: Uuid, reported: ReportedState, revision: u64) -> DirectoryRecord {
        record_generation(gear, id, reported, revision, 1)
    }

    fn record_generation(
        gear: &str,
        id: Uuid,
        reported: ReportedState,
        revision: u64,
        generation: u64,
    ) -> DirectoryRecord {
        DirectoryRecord {
            instance: Arc::new(
                GearInstance::new(gear, id)
                    .with_rest_endpoint(Endpoint::http("127.0.0.1", 8080))
                    .with_reported_state(reported),
            ),
            session_id: Uuid::nil(),
            lease_id: Uuid::nil(),
            generation,
            revision,
            registration_revision: 1,
            lease_expires_at: SystemTime::now() + Duration::from_secs(60),
            claims: Arc::default(),
        }
    }

    fn replica() -> DirectoryReplica {
        DirectoryReplica::new(Arc::new(GearManager::new()))
    }

    fn state_of(replica: &DirectoryReplica, gear: &str) -> Option<InstanceState> {
        replica
            .manager()
            .instances_of(gear)
            .first()
            .map(|i| i.state())
    }

    /// Sweep with the clock moved past every lease and tombstone retention.
    fn sweep_after_lapse(replica: &DirectoryReplica) {
        replica.sweep(Instant::now() + Duration::from_secs(3600));
    }

    #[test]
    fn upsert_older_than_held_revision_is_dropped() {
        let replica = replica();
        let id = Uuid::new_v4();
        replica
            .apply_write(record("gear", id, ReportedState::Draining, 2))
            .unwrap();

        // The feed delivers the earlier write after this replica applied its own.
        replica
            .apply_change(record("gear", id, ReportedState::Serving, 1))
            .unwrap();
        assert_eq!(state_of(&replica, "gear"), Some(InstanceState::Draining));

        replica
            .apply_change(record("gear", id, ReportedState::Serving, 3))
            .unwrap();
        assert_eq!(state_of(&replica, "gear"), Some(InstanceState::Healthy));
    }

    #[test]
    fn full_records_merge_a_newer_lease_with_held_metadata() {
        for snapshot in [false, true] {
            let replica = replica();
            let id = Uuid::new_v4();
            let endpoint = Endpoint::http("127.0.0.1", 9090);
            let held = DirectoryRecord {
                instance: Arc::new(
                    GearInstance::new("gear", id)
                        .with_rest_endpoint(endpoint.clone())
                        .with_grpc_service("current.Service", endpoint.clone())
                        .with_reported_state(ReportedState::Serving),
                ),
                session_id: Uuid::nil(),
                lease_id: Uuid::nil(),
                registration_revision: 2,
                ..record("gear", id, ReportedState::Serving, 2)
            };
            replica.apply_change(held).unwrap();

            let incoming = DirectoryRecord {
                session_id: Uuid::nil(),
                lease_id: Uuid::nil(),
                lease_expires_at: SystemTime::now() + Duration::from_secs(120),
                ..record("gear", id, ReportedState::Draining, 3)
            };
            let apply = |record| {
                if snapshot {
                    replica.replace_snapshot(vec![record], Instant::now());
                } else {
                    replica.apply_change(record).unwrap();
                }
            };
            apply(incoming.clone());
            let instances = replica.manager().instances_of("gear");
            assert_eq!(instances.len(), 1);
            assert_eq!(instances[0].rest_endpoint.as_ref(), Some(&endpoint));
            assert!(instances[0].grpc_services.contains_key("current.Service"));
            assert_eq!(instances[0].state(), InstanceState::Draining);
            {
                let state = replica.state.lock();
                let versions = &state.versions;
                let held = &versions[&("gear".to_owned(), id)];
                assert_eq!(held.registration_revision, 2);
                assert_eq!(held.revision, 3);
                assert_eq!(held.lease_expires_at, incoming.lease_expires_at);
            }

            replica.apply_removal("gear", id, incoming.generation);
            apply(incoming);
            assert!(replica.manager().instances_of("gear").is_empty());
        }
    }

    #[test]
    fn renewal_preserves_metadata_from_a_claim_refresh() {
        let replica = replica();
        let id = Uuid::new_v4();
        let stale = Arc::new(
            GearInstance::new("gear", id)
                .with_grpc_service("example.Service", Endpoint::http("127.0.0.1", 50051))
                .with_reported_state(ReportedState::Draining),
        );
        replica
            .apply_change(record("gear", id, ReportedState::Serving, 2))
            .expect("apply claim-filtered record");
        replica
            .apply_renewal(DirectoryRecord {
                instance: stale,
                session_id: Uuid::nil(),
                lease_id: Uuid::nil(),
                ..record("gear", id, ReportedState::Draining, 3)
            })
            .expect("apply renewal from previous projection");
        let instances = replica.manager().instances_of("gear");
        assert!(instances[0].grpc_services.is_empty());
        assert_eq!(instances[0].state(), InstanceState::Draining);
    }

    #[test]
    fn a_claim_observed_before_registration_fences_delayed_records_and_snapshots() {
        let replica = replica();
        let id = Uuid::new_v4();
        let service = "example.Service";
        let endpoint = Endpoint::http("127.0.0.1", 50051);
        let mut stale = record("gear", id, ReportedState::Serving, 1);
        Arc::make_mut(&mut stale.instance)
            .grpc_services
            .insert(service.into(), endpoint.clone());
        stale.claims = Arc::new(HashMap::from([(
            service.into(),
            ServiceClaim {
                endpoint,
                version: 1,
                visible: true,
            },
        )]));
        // The claim removal arrives before this replica learns the registration.
        replica
            .apply_claim(service.into(), 2, ClaimOwner::Unclaimed)
            .unwrap();
        replica.apply_change(stale.clone()).unwrap();
        assert!(
            replica.manager().instances_of("gear")[0]
                .grpc_services
                .is_empty()
        );

        // A new claim becomes visible, even if an old record still has a service.
        replica
            .apply_claim(service.into(), 3, ClaimOwner::Gear("gear".into()))
            .unwrap();
        let late_absent = |record: &DirectoryRecord| {
            let mut older = record.clone();
            Arc::make_mut(&mut older.instance).grpc_services.clear();
            let claim = Arc::make_mut(&mut older.claims).get_mut(service).unwrap();
            claim.visible = false;
            claim.version = 2;
            older
        };
        replica.replace_snapshot(vec![late_absent(&stale)], Instant::now());
        assert!(
            replica.manager().instances_of("gear")[0]
                .grpc_services
                .contains_key(service)
        );
        replica.apply_change(late_absent(&stale)).unwrap();
        assert!(
            replica.manager().instances_of("gear")[0]
                .grpc_services
                .contains_key(service)
        );

        replica.apply_removal("gear", id, stale.generation);
        replica
            .apply_claim(service.into(), 4, ClaimOwner::Unclaimed)
            .unwrap();
        replica.apply_change(stale.clone()).unwrap();
        assert!(replica.manager().instances_of("gear").is_empty());

        let mut successor = record_generation("gear", id, ReportedState::Draining, 1, 2);
        // Old records and claim updates must not replace the successor metadata.
        successor.registration_revision = 2;
        replica.apply_change(successor).unwrap();
        replica.apply_change(stale).unwrap();
        replica
            .apply_claim(service.into(), 3, ClaimOwner::Gear("gear".into()))
            .unwrap();
        let instances = replica.manager().instances_of("gear");
        assert_eq!(instances[0].state(), InstanceState::Draining);
        assert!(instances[0].grpc_services.is_empty());
    }

    /// A shared claim exposes the service of each configured publisher and of
    /// no other gear, whichever of the claim and the record arrives first.
    #[test]
    fn shared_claim_visibility_follows_the_scoped_policy() {
        const SERVICE: &str = "billing.v1.Rates";
        for claim_first in [true, false] {
            for (gear, listed) in [("ecb", true), ("unlisted", false)] {
                let replica = replica();
                let publishers = [("ecb".to_owned(), vec!["gts:ecb".to_owned()])].into();
                replica.manager().set_scoped_contracts(Arc::new(
                    ScopedContractPolicy::default()
                        .with_contract("billing.Rates.v1", Some(SERVICE), &publishers)
                        .unwrap(),
                ));
                // Observed while the claim was still vacant.
                let mut observed = record(gear, Uuid::new_v4(), ReportedState::Serving, 1);
                observed.claims = Arc::new(HashMap::from([(
                    SERVICE.to_owned(),
                    ServiceClaim {
                        endpoint: Endpoint::http("127.0.0.1", 9000),
                        version: 1,
                        visible: false,
                    },
                )]));
                let share = || {
                    replica
                        .apply_claim(SERVICE.into(), 2, ClaimOwner::Shared)
                        .unwrap();
                };
                if claim_first {
                    share();
                }
                replica.apply_change(observed).unwrap();
                if !claim_first {
                    share();
                }
                let stored = &replica.manager().instances_of(gear)[0];
                assert_eq!(
                    stored.grpc_services.contains_key(SERVICE),
                    listed,
                    "{gear} claim_first={claim_first}"
                );
            }
        }
    }

    #[test]
    fn claim_changes_do_not_fence_snapshot_removal_or_replacement() {
        for replace in [false, true] {
            for delayed_lease_revision in [None, Some(1), Some(2)] {
                let replica = replica();
                let id = Uuid::new_v4();
                let service = "example.Service";
                let endpoint = Endpoint::http("127.0.0.1", 50051);
                let mut initial = record("gear", id, ReportedState::Serving, 2);
                initial.claims = Arc::new(HashMap::from([(
                    service.into(),
                    ServiceClaim {
                        endpoint: endpoint.clone(),
                        version: 1,
                        visible: false,
                    },
                )]));
                replica.replace_snapshot(vec![initial.clone()], Instant::now());
                let scan_started = Instant::now();
                if let Some(revision) = delayed_lease_revision {
                    let mut refresh = initial;
                    refresh.revision = revision;
                    Arc::make_mut(&mut refresh.instance)
                        .grpc_services
                        .insert(service.to_owned(), endpoint.clone());
                    refresh.claims = Arc::new(HashMap::from([(
                        service.into(),
                        ServiceClaim {
                            endpoint,
                            version: 2,
                            visible: true,
                        },
                    )]));
                    replica.apply_change(refresh).unwrap();
                } else {
                    replica
                        .apply_claim(service.into(), 2, ClaimOwner::Gear("gear".into()))
                        .unwrap();
                }
                assert!(
                    replica.manager().instances_of("gear")[0]
                        .grpc_services
                        .contains_key(service)
                );
                let records = if replace {
                    vec![record_generation("gear", id, ReportedState::Draining, 1, 2)]
                } else {
                    Vec::new()
                };
                replica.replace_snapshot(records, scan_started);
                if replace {
                    let instances = replica.manager().instances_of("gear");
                    assert_eq!(instances[0].state(), InstanceState::Draining);
                    assert!(instances[0].grpc_services.is_empty());
                } else {
                    assert!(replica.manager().instances_of("gear").is_empty());
                }
            }
        }
    }

    #[test]
    fn late_registration_updates_metadata_and_retains_newer_heartbeat() {
        let replica = replica();
        let id = Uuid::new_v4();
        let heartbeat = record("gear", id, ReportedState::Draining, 3);
        let heartbeat_deadline = heartbeat.lease_expires_at;
        replica.apply_change(heartbeat).expect("apply heartbeat");

        let endpoint = Endpoint::http("127.0.0.1", 9090);
        let late_registration = DirectoryRecord {
            instance: Arc::new(
                GearInstance::new("gear", id)
                    .with_rest_endpoint(endpoint.clone())
                    .with_reported_state(ReportedState::Serving),
            ),
            session_id: Uuid::nil(),
            lease_id: Uuid::nil(),
            generation: 1,
            revision: 2,
            registration_revision: 2,
            lease_expires_at: SystemTime::UNIX_EPOCH,
            claims: Arc::default(),
        };
        replica
            .apply_change(late_registration)
            .expect("apply registration that preceded the heartbeat");

        let instances = replica.manager().instances_of("gear");
        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].rest_endpoint.as_ref(), Some(&endpoint));
        assert_eq!(instances[0].state(), InstanceState::Draining);
        let state = replica.state.lock();
        let versions = &state.versions;
        let held = &versions[&("gear".to_owned(), id)];
        assert_eq!(held.revision, 3);
        assert_eq!(held.registration_revision, 2);
        assert_eq!(held.lease_expires_at, heartbeat_deadline);
    }

    #[test]
    fn write_racing_a_removal_is_dropped() {
        let replica = replica();
        let id = Uuid::new_v4();
        replica
            .apply_change(record("gear", id, ReportedState::Starting, 1))
            .unwrap();

        replica.apply_removal("gear", id, 1);
        replica
            .apply_write(record("gear", id, ReportedState::Serving, 2))
            .unwrap();
        assert_eq!(state_of(&replica, "gear"), None);

        // A write issued after the removal (re-registration) applies at once.
        replica
            .apply_write(record_generation("gear", id, ReportedState::Starting, 1, 2))
            .unwrap();
        assert_eq!(state_of(&replica, "gear"), Some(InstanceState::Registered));
    }

    #[test]
    fn stale_write_cannot_overwrite_a_reregistration() {
        let replica = replica();
        let id = Uuid::new_v4();
        replica
            .apply_change(record("gear", id, ReportedState::Serving, 4))
            .unwrap();

        // Removed and re-registered elsewhere; the new generation restarts
        // its revisions.
        replica.apply_removal("gear", id, 1);
        replica
            .apply_change(record_generation("gear", id, ReportedState::Starting, 1, 2))
            .unwrap();

        // This replica's write issued before the removal lands late.
        replica
            .apply_write(record("gear", id, ReportedState::Draining, 5))
            .unwrap();
        assert_eq!(state_of(&replica, "gear"), Some(InstanceState::Registered));

        replica
            .apply_change(record_generation("gear", id, ReportedState::Serving, 2, 2))
            .unwrap();
        assert_eq!(state_of(&replica, "gear"), Some(InstanceState::Healthy));
    }

    #[test]
    fn proven_renewal_restores_a_locally_expired_generation() {
        let replica = DirectoryReplica::new(Arc::new(
            GearManager::new().with_lease_policy(Duration::from_secs(1), Duration::ZERO),
        ));
        let id = Uuid::new_v4();
        let mut lapsed = record("gear", id, ReportedState::Serving, 1);
        lapsed.lease_expires_at = SystemTime::now();
        replica.apply_change(lapsed).unwrap();
        replica.sweep(Instant::now() + Duration::from_millis(10));
        assert!(replica.manager().instances_of("gear").is_empty());

        replica
            .apply_write(record("gear", id, ReportedState::Serving, 2))
            .unwrap();

        assert_eq!(state_of(&replica, "gear"), Some(InstanceState::Healthy));
    }

    #[test]
    fn equal_generation_with_a_different_lease_owner_fails_closed() {
        for snapshot in [false, true] {
            let replica = replica();
            let id = Uuid::new_v4();
            let known = record("gear", id, ReportedState::Serving, 1);
            replica.apply_change(known.clone()).unwrap();
            let mut other = record("gear", id, ReportedState::Serving, 2);
            other.lease_id = Uuid::new_v4();

            if snapshot {
                replica.replace_snapshot(vec![other], Instant::now());
            } else {
                replica.apply_renewal(other).unwrap();
            }
            assert_eq!(state_of(&replica, "gear"), None);
            replica.apply_change(known).unwrap();
            assert_eq!(state_of(&replica, "gear"), None);
            replica
                .apply_change(record_generation("gear", id, ReportedState::Serving, 1, 2))
                .unwrap();
            assert_eq!(state_of(&replica, "gear"), Some(InstanceState::Healthy));
        }
    }

    #[test]
    fn delayed_removal_does_not_remove_a_new_registration() {
        let replica = replica();
        let id = Uuid::new_v4();
        replica
            .apply_change(record_generation("gear", id, ReportedState::Serving, 1, 2))
            .unwrap();

        replica.apply_removal("gear", id, 1);

        assert_eq!(state_of(&replica, "gear"), Some(InstanceState::Healthy));
    }

    #[test]
    fn snapshot_does_not_overwrite_a_newer_acknowledged_write() {
        let replica = replica();
        let id = Uuid::new_v4();
        let old = record("gear", id, ReportedState::Starting, 1);
        replica.apply_change(old.clone()).unwrap();
        let scan_started = Instant::now();

        replica
            .apply_write(record("gear", id, ReportedState::Draining, 2))
            .unwrap();
        replica.replace_snapshot(vec![old], scan_started);

        assert_eq!(state_of(&replica, "gear"), Some(InstanceState::Draining));
    }

    #[test]
    fn snapshot_that_missed_a_pending_registration_preserves_its_acknowledgment() {
        let replica = replica();
        let id = Uuid::new_v4();
        let registered = record("gear", id, ReportedState::Serving, 1);
        // The scan began while the register was still in flight, so its
        // snapshot cannot contain the record published before installation.
        let scan_started = Instant::now();
        let snapshot = Vec::new();
        replica.apply_write(registered.clone()).unwrap();
        replica.replace_snapshot(snapshot, scan_started);
        assert_eq!(state_of(&replica, "gear"), Some(InstanceState::Healthy));

        replica.apply_removal("gear", id, registered.generation);
        replica.apply_change(registered).unwrap();
        assert_eq!(state_of(&replica, "gear"), None);
    }

    #[test]
    fn snapshot_keeps_newer_records_removes_missing_and_skips_pinned_violations() {
        let replica = replica();
        replica.manager().set_grpc_service_owners(HashMap::from([(
            "pinned.Service".to_owned(),
            "owner".to_owned(),
        )]));
        let kept = Uuid::new_v4();
        let missing = Uuid::new_v4();
        replica
            .apply_change(record("gear", kept, ReportedState::Serving, 5))
            .unwrap();
        replica
            .apply_change(record("gear", missing, ReportedState::Serving, 1))
            .unwrap();

        // The held revision of `kept` is newer than the snapshot's, so the
        // local copy (with its REST endpoint) survives. A squatter on a pinned
        // name must not keep the rest of the snapshot from loading.
        let older = DirectoryRecord {
            instance: Arc::new(
                GearInstance::new("gear", kept).with_reported_state(ReportedState::Draining),
            ),
            session_id: Uuid::nil(),
            lease_id: Uuid::nil(),
            ..record("gear", kept, ReportedState::Draining, 1)
        };
        let squatter = DirectoryRecord {
            instance: Arc::new(
                GearInstance::new("squatter", Uuid::new_v4())
                    .with_grpc_service("pinned.Service", Endpoint::http("127.0.0.1", 9000))
                    .with_reported_state(ReportedState::Serving),
            ),
            session_id: Uuid::nil(),
            lease_id: Uuid::nil(),
            ..record("squatter", Uuid::new_v4(), ReportedState::Serving, 1)
        };
        replica.replace_snapshot(vec![older, squatter], Instant::now());

        let instances = replica.manager().instances_of("gear");
        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].instance_id, kept);
        assert_eq!(
            instances[0].rest_endpoint,
            Some(Endpoint::http("127.0.0.1", 8080))
        );
        assert_eq!(instances[0].state(), InstanceState::Healthy);
        assert!(replica.manager().instances_of("squatter").is_empty());

        // The missing record is tombstoned: a late feed item cannot revive it.
        replica
            .apply_change(record("gear", missing, ReportedState::Serving, 1))
            .unwrap();
        assert_eq!(replica.manager().instances_of("gear").len(), 1);
    }

    #[test]
    fn late_record_after_tombstone_eviction_stays_unobservable() {
        let replica = DirectoryReplica::new(Arc::new(
            GearManager::new().with_lease_policy(Duration::from_secs(1), Duration::from_secs(2)),
        ));
        let id = Uuid::new_v4();
        replica.apply_removal("gear", id, 1);
        replica.sweep(Instant::now() + Duration::from_secs(5));
        assert_eq!(replica.tracked(), 0);

        // A write issued before the removal arrives long after: its lease
        // lapsed with the tombstone, so it cannot bring the instance back.
        let mut late = record("gear", id, ReportedState::Serving, 1);
        late.lease_expires_at = SystemTime::now() - Duration::from_secs(5);
        replica.apply_change(late).unwrap();
        assert_eq!(state_of(&replica, "gear"), None);
    }

    #[test]
    fn tombstones_are_evicted_after_ttl_plus_grace() {
        let replica = replica();
        for _ in 0..3 {
            let id = Uuid::new_v4();
            replica
                .apply_change(record("gear", id, ReportedState::Serving, 1))
                .unwrap();
            replica.apply_removal("gear", id, 1);
        }
        replica.apply_removal("gear", Uuid::new_v4(), 7);
        replica.sweep(Instant::now());
        assert_eq!(replica.tracked(), 4);

        sweep_after_lapse(&replica);
        assert_eq!(replica.tracked(), 0);
    }
}
