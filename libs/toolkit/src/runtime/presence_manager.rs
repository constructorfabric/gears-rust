//! Per-process lease renewal for every directory record the process registered
//! (`cpt-cf-adr-directory-persistence-and-replication`, `cpt-cf-component-oop-bootstrap`).
//!
//! Under the lease model a registration is only kept observable while its lease
//! is renewed. Several registrars in one process write directory records — the
//! `OoP` presence loop, grpc-hub's gRPC registrar, [`RestAdvertiser`], and
//! event-broker's role registration. The [`PresenceManager`] is the single
//! per-process owner of renewal for *all* of those records: whoever registers a
//! record hands it to the manager, which then renews it on one timer,
//! re-registers it if the directory forgets it, and serializes its own writes
//! so recovery and a concurrent registration cannot reach the directory out of
//! order (DESIGN's "one writer per instance record").
//!
//! The state each record reports (`Starting` / `Serving` / `Draining`) comes
//! from the process readiness signal (see [`ReportedStateSource`]: full
//! readiness in the `OoP` serve path, the dependency/drain checker in-process),
//! so readiness and drain are reflected in the directory without each registrar
//! tracking them itself.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use cf_system_sdks::directory::{
    DirectoryClient, DirectoryInvalidArgument, DirectoryLeaseConflict, DirectoryNotFound,
    DirectoryPermissionDenied, RegisterAck, RegisterInstanceInfo, RegistrationLease, ReportedState,
};

use crate::runtime::readiness::{DependencyChecker, ReadinessLifecycle, ReadinessState};

/// Where a [`PresenceManager`] reads the state to report for this process,
/// evaluated at each renewal: `Starting` while not ready, `Serving`
/// once ready, `Draining` while shutting down.
///
/// Using the *readiness* signal — not dependency resolution alone — keeps a gear
/// that is failing its readiness check from advertising itself as `Serving`.
/// There are exactly two process topologies, so this is a closed set rather than
/// an open trait.
pub enum ReportedStateSource {
    /// The `OoP` serve path's full readiness: startup completion, dependency
    /// resolution, healthchecks and drain (ADR-0005). `Ready`/`Degraded` are
    /// serving; anything else (including an `Unhealthy` healthcheck) is not.
    Readiness(Arc<ReadinessState>),
    /// The in-process host's dependency/drain signal — it has no aggregate
    /// readiness object, so this is the best available source.
    Dependencies(Arc<DependencyChecker>),
}

impl ReportedStateSource {
    /// The state to report right now.
    pub async fn reported_state(&self) -> ReportedState {
        match self {
            Self::Readiness(readiness) => match readiness.evaluate().await.state {
                ReadinessLifecycle::Draining => ReportedState::Draining,
                ReadinessLifecycle::Ready | ReadinessLifecycle::Degraded => ReportedState::Serving,
                ReadinessLifecycle::Starting => ReportedState::Starting,
            },
            Self::Dependencies(deps) => {
                if deps.is_draining() {
                    ReportedState::Draining
                } else if deps.all_resolved() {
                    ReportedState::Serving
                } else {
                    ReportedState::Starting
                }
            }
        }
    }
}

/// Lower bound on the renewal cadence, so a tiny or zero lease TTL cannot turn
/// the renewal loop into a hot loop.
const MIN_RENEWAL_INTERVAL: Duration = Duration::from_secs(1);

/// Union `incoming` with a half already tracked for the same record, mirroring
/// the directory's half-preserving merge (`GearInstance::with_metadata_of`): a
/// present half in `incoming` replaces the stored one, an absent half keeps it.
/// Keeps the renewal snapshot complete when grpc-hub and the REST advertiser
/// register different halves of one `(gear, instance_id)`.
fn merge_registration(
    stored: &RegisterInstanceInfo,
    mut incoming: RegisterInstanceInfo,
) -> RegisterInstanceInfo {
    if incoming.grpc_services.is_empty() {
        incoming.grpc_services.clone_from(&stored.grpc_services);
    }
    if incoming.rest_endpoint.is_none() {
        incoming.rest_endpoint.clone_from(&stored.rest_endpoint);
    }
    if incoming.openapi_spec_hash.is_none() {
        incoming
            .openapi_spec_hash
            .clone_from(&stored.openapi_spec_hash);
    }
    if incoming.labels.is_empty() {
        incoming.labels.clone_from(&stored.labels);
    }
    if incoming.version.is_none() {
        incoming.version.clone_from(&stored.version);
    }
    if incoming.reported_state.is_none() {
        incoming.reported_state = stored.reported_state;
    }
    incoming
}

/// Identifies a tracked record within the process.
type RecordKey = (String, String);

struct TrackedRecord {
    desired: RegisterInstanceInfo,
    /// Keep a create request stable until the directory acknowledges it.
    create: Option<RegisterInstanceInfo>,
    lease: Option<RegistrationLease>,
    dirty: bool,
    fenced: bool,
}

impl TrackedRecord {
    fn new(info: RegisterInstanceInfo) -> Self {
        Self {
            desired: info,
            create: None,
            lease: None,
            dirty: true,
            fenced: false,
        }
    }

    fn expire(&mut self) {
        self.desired.session_id = uuid::Uuid::now_v7();
        self.lease = None;
        self.create = None;
        self.dirty = true;
    }
}

#[derive(Default)]
struct Inner {
    records: HashMap<RecordKey, TrackedRecord>,
    closed: bool,
}

/// Owns lease renewal and shutdown for every Directory record in the process.
pub struct PresenceManager {
    directory: Arc<dyn DirectoryClient>,
    readiness: ReportedStateSource,
    fallback_interval: Duration,
    lease_ttl: parking_lot::Mutex<Option<Duration>>,
    /// Serialize registration writes and shutdown. Heartbeats run outside the
    /// lock, so their results are applied only to the same tracked lease.
    inner: tokio::sync::Mutex<Inner>,
    /// Wakes the renewal loop for an out-of-band renewal (e.g. the immediate
    /// `Draining` heartbeat at the start of drain).
    wake: Notify,
}

impl PresenceManager {
    /// Create a manager that renews through `directory`, reporting the state
    /// from `readiness`, and heartbeating at `fallback_interval` until a
    /// registration teaches it the directory's lease TTL.
    #[must_use]
    pub fn new(
        directory: Arc<dyn DirectoryClient>,
        readiness: ReportedStateSource,
        fallback_interval: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            directory,
            readiness,
            fallback_interval,
            lease_ttl: parking_lot::Mutex::new(None),
            inner: tokio::sync::Mutex::new(Inner::default()),
            wake: Notify::new(),
        })
    }

    /// The renewal cadence: a third of the granted lease TTL, or the
    /// configured fallback when the directory returned none, clamped so it can
    /// never hot-loop.
    fn renewal_interval(&self) -> Duration {
        let base = self
            .lease_ttl
            .lock()
            .map_or(self.fallback_interval, |ttl| ttl / 3);
        base.max(MIN_RENEWAL_INTERVAL)
    }

    /// Publish metadata and remember it for renewal and recovery. Multiple
    /// registrars share one lease and contribute their respective metadata.
    ///
    /// # Errors
    /// Returns the Directory error or an error if this manager has shut down.
    pub async fn register(&self, mut info: RegisterInstanceInfo) -> anyhow::Result<()> {
        let key = (info.gear.clone(), info.instance_id.clone());
        let mut inner = self.inner.lock().await;
        anyhow::ensure!(
            !inner.closed,
            "presence manager is draining; registration rejected"
        );
        info.reported_state = Some(self.readiness.reported_state().await);
        info.lease = None;
        let record = inner
            .records
            .entry(key)
            .or_insert_with(|| TrackedRecord::new(info.clone()));
        info.session_id = record.desired.session_id;
        let merged = merge_registration(&record.desired, info);
        record.dirty |= merged != record.desired;
        record.desired = merged;
        self.publish(record).await
    }

    async fn publish(&self, record: &mut TrackedRecord) -> anyhow::Result<()> {
        if record.fenced {
            return Err(DirectoryLeaseConflict.into());
        }
        if record.lease.is_none() {
            let create = record
                .create
                .get_or_insert_with(|| record.desired.clone())
                .clone();
            let ack = self.directory.register_with_lease(create.clone()).await;
            let ack = Self::handle_registration_result(record, ack)?;
            record.lease = Some(ack.lease);
            record.dirty = create != record.desired;
            record.create = None;
            self.remember_ttl(ack);
        }
        if record.dirty {
            let mut update = record.desired.clone();
            update.lease = record.lease;
            let ack = self.directory.register_with_lease(update).await;
            let ack = Self::handle_registration_result(record, ack)?;
            record.lease = Some(ack.lease);
            record.dirty = false;
            self.remember_ttl(ack);
        }
        Ok(())
    }

    fn handle_registration_result(
        record: &mut TrackedRecord,
        result: anyhow::Result<RegisterAck>,
    ) -> anyhow::Result<RegisterAck> {
        if let Err(error) = &result {
            if error.is::<DirectoryLeaseConflict>() {
                record.fenced = true;
            } else if error.is::<DirectoryNotFound>() {
                record.expire();
            } else if record.lease.is_none()
                && (error.is::<DirectoryInvalidArgument>()
                    || error.is::<DirectoryPermissionDenied>())
            {
                record.fenced = true;
            }
        }
        result
    }

    fn remember_ttl(&self, ack: RegisterAck) {
        if let Some(ttl) = ack.lease_ttl {
            let mut current = self.lease_ttl.lock();
            if current.is_none_or(|old| ttl < old) {
                self.wake.notify_one();
            }
            *current = Some(ttl);
        }
    }

    /// Stop renewing and deregister the lease owned by this manager.
    ///
    /// # Errors
    /// Returns the Directory error when deregistration fails.
    pub async fn deregister(&self, gear: &str, instance_id: &str) -> anyhow::Result<()> {
        let mut inner = self.inner.lock().await;
        let record = inner
            .records
            .remove(&(gear.to_owned(), instance_id.to_owned()));
        if let Some(lease) = record.and_then(|record| record.lease) {
            self.directory
                .deregister_instance(gear, instance_id, lease)
                .await?;
        }
        Ok(())
    }

    /// Request an immediate renewal pass. Used at the start of drain so the
    /// directory (and the edge) sees `Draining` without waiting for the next
    /// tick. Readiness must already be flipped to draining before calling this.
    pub fn begin_drain(&self) {
        self.wake.notify_one();
    }

    /// Run the renewal loop until `cancel` fires. Each pass heartbeats every
    /// tracked record with the current reported state; a record the directory
    /// has forgotten (`NOT_FOUND`) is re-registered, so recovery after a
    /// directory restart or an eviction takes one heartbeat.
    pub async fn run(self: Arc<Self>, cancel: CancellationToken) {
        loop {
            let interval = self.renewal_interval();
            tokio::select! {
                () = cancel.cancelled() => break,
                () = self.wake.notified() => {}
                () = tokio::time::sleep(interval) => {}
            }
            self.renew_all().await;
        }
        tracing::debug!("presence manager renewal loop stopped");
    }

    async fn renew_all(&self) {
        let reported = self.readiness.reported_state().await;
        let records = self
            .inner
            .lock()
            .await
            .records
            .iter()
            .filter(|(_, record)| !record.fenced)
            .map(|(key, record)| (key.clone(), record.lease))
            .collect::<Vec<_>>();
        for (key, lease) in records {
            let (gear, instance_id) = &key;
            let result = if let Some(lease) = lease {
                self.directory
                    .heartbeat(gear, instance_id, lease, Some(reported))
                    .await
            } else {
                Ok(())
            };

            let mut inner = self.inner.lock().await;
            let Some(record) = inner.records.get_mut(&key) else {
                continue;
            };
            if record.fenced || record.lease != lease {
                continue;
            }
            if let Err(error) = result {
                if error.is::<DirectoryLeaseConflict>() {
                    record.fenced = true;
                    tracing::warn!(gear, instance_id, %error, "registration ownership lost");
                    continue;
                }
                if error.is::<DirectoryNotFound>() {
                    record.expire();
                } else {
                    tracing::warn!(gear, instance_id, %error, "heartbeat failed; will retry next pass");
                    continue;
                }
            }
            if record.dirty {
                record.desired.reported_state = Some(reported);
                if let Err(error) = self.publish(record).await {
                    tracing::warn!(gear, instance_id, %error, "registration failed");
                }
            }
        }
    }

    /// Close this manager and deregister each acknowledged registration after
    /// the drain window. Writes already in flight settle before this runs.
    pub async fn deregister_all(&self) {
        let mut inner = self.inner.lock().await;
        inner.closed = true;
        for ((gear, instance_id), record) in inner.records.drain() {
            if let Some(lease) = record.lease
                && let Err(error) = self
                    .directory
                    .deregister_instance(&gear, &instance_id, lease)
                    .await
            {
                tracing::warn!(gear, instance_id, %error, "deregistration during shutdown failed");
            }
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "presence_manager_tests.rs"]
mod tests;
