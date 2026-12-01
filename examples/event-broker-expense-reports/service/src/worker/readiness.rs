//! Whether the worker's tenant consumers joined their groups: the worker
//! role's healthcheck, fed by one listener per tenant consumer.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use event_broker_sdk::{
    AssignedPartition, ConsumerError, ConsumerGroupId, ConsumerRuntimeEvent,
    ConsumerRuntimeListener, Position,
};
use tokio::sync::Notify;
use toolkit::{Healthcheck, HealthcheckResult};
use uuid::Uuid;

use super::ReplicaId;

/// Whether every tenant consumer joined its group. Unhealthy until then, so
/// `/readyz` answers 503 and the Directory lists the instance as registered,
/// not healthy.
///
/// Each consumer reports through its own [`TenantReadiness`], which runs on
/// the consumer's own task. The lock is held only for one update and its log
/// line, or one read, never across an await.
pub struct WorkerReadiness {
    replica: ReplicaId,
    /// The configured tenants, in configuration order.
    tenants: Vec<Uuid>,
    state: Mutex<Joined>,
    /// Set when the ready line is logged and cleared when a joined tenant is
    /// forgotten, so the line is logged once per transition to ready: a
    /// consumer that joins again while every tenant is joined does not log
    /// it twice.
    ready_logged: AtomicBool,
    /// One per configured tenant, notified once after each of its joins is
    /// recorded. A `notify_one` with no waiter stores a permit, so a join
    /// recorded while its supervisor is busy still wakes its next wait.
    joins: BTreeMap<Uuid, Arc<Notify>>,
}

/// The tenants whose consumer joined, and the partitions each was last seen
/// with.
#[derive(Default)]
struct Joined {
    tenants: BTreeSet<Uuid>,
    assigned: BTreeMap<Uuid, Vec<u32>>,
}

impl std::fmt::Debug for WorkerReadiness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerReadiness")
            .field("replica", &self.replica)
            .field("tenants", &self.tenants)
            .finish_non_exhaustive()
    }
}

impl WorkerReadiness {
    /// No tenant joined yet. `tenants` are the configured tenants, in
    /// configuration order, as the ready line names them.
    #[must_use]
    pub fn new(replica: ReplicaId, tenants: Vec<Uuid>) -> Self {
        let joins = tenants
            .iter()
            .map(|tenant| (*tenant, Arc::new(Notify::new())))
            .collect();
        Self {
            replica,
            tenants,
            state: Mutex::new(Joined::default()),
            ready_logged: AtomicBool::new(false),
            joins,
        }
    }

    /// The listener of `tenant`'s consumer, which joins `group`.
    #[must_use]
    pub fn listener(self: &Arc<Self>, tenant: Uuid, group: ConsumerGroupId) -> TenantReadiness {
        TenantReadiness {
            readiness: Arc::clone(self),
            tenant,
            group,
        }
    }

    /// The pod the worker's lines name.
    pub(super) fn replica(&self) -> &ReplicaId {
        &self.replica
    }

    /// The notifier of `tenant`'s joins: notified once after each join of its
    /// consumer is recorded, holding a permit until it is awaited. A tenant
    /// outside the configured ones gets one that no join notifies.
    #[must_use]
    pub fn join_notifier(&self, tenant: Uuid) -> Arc<Notify> {
        self.joins.get(&tenant).cloned().unwrap_or_default()
    }

    /// Whether `tenant`'s consumer joined its group since the process started
    /// or since [`WorkerReadiness::forget`] last cleared it.
    #[must_use]
    pub fn has_joined(&self, tenant: Uuid) -> bool {
        self.lock().tenants.contains(&tenant)
    }

    /// Clears `tenant`'s join and the partitions it was last seen with, so the
    /// worker is Unhealthy until its consumer joins again; when `tenant` had
    /// joined, the ready line is logged again at the next transition to
    /// ready.
    pub fn forget(&self, tenant: Uuid) {
        let mut joined = self.lock();
        if joined.tenants.remove(&tenant) {
            self.ready_logged.store(false, Ordering::SeqCst);
        }
        joined.assigned.remove(&tenant);
    }

    /// `tenant`'s consumer joined `group` with `partitions`: logged, and when
    /// that makes every tenant joined, once per transition to ready, the
    /// worker logs that it is ready. Then the tenant's join notifier is
    /// notified.
    fn joined(&self, tenant: Uuid, group: ConsumerGroupId, partitions: Vec<u32>) {
        let mut joined = self.lock();
        tracing::info!(
            replica = %self.replica,
            tenant = %tenant,
            group = %group,
            partitions = %Self::partitions_text(&partitions),
            "worker joined its group"
        );
        joined.tenants.insert(tenant);
        joined.assigned.insert(tenant, partitions);
        let every_tenant_joined = self.every_tenant_joined(&joined);
        if every_tenant_joined && !self.ready_logged.swap(true, Ordering::SeqCst) {
            tracing::info!(
                replica = %self.replica,
                tenants = %self
                    .tenants
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
                "worker ready: every tenant consumer joined"
            );
        }
        drop(joined);
        if let Some(notifier) = self.joins.get(&tenant) {
            notifier.notify_one();
        }
    }

    /// `tenant`'s consumer reads `partitions` now: logged only when they
    /// differ from the ones it was last seen with.
    fn reassigned(&self, tenant: Uuid, group: ConsumerGroupId, partitions: Vec<u32>) {
        let mut joined = self.lock();
        if joined.assigned.get(&tenant) != Some(&partitions) {
            tracing::info!(
                replica = %self.replica,
                tenant = %tenant,
                group = %group,
                partitions = %Self::partitions_text(&partitions),
                "partitions reassigned"
            );
            joined.assigned.insert(tenant, partitions);
        }
    }

    /// `tenant`'s consumer starts reading `partition` from `position`.
    fn resuming(&self, tenant: Uuid, partition: u32, position: &Position) {
        tracing::info!(
            replica = %self.replica,
            tenant = %tenant,
            partition,
            position = %Self::position_text(position),
            "resuming partition from the stored offset"
        );
    }

    fn every_tenant_joined(&self, joined: &Joined) -> bool {
        self.tenants
            .iter()
            .all(|tenant| joined.tenants.contains(tenant))
    }

    /// `partitions`, in the order given, joined by `, `.
    fn partitions_text(partitions: &[u32]) -> String {
        partitions
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// `earliest`, `latest`, `after <sequence>` or `at <RFC 3339 instant>`.
    fn position_text(position: &Position) -> String {
        match position {
            Position::Earliest => "earliest".to_owned(),
            Position::Latest => "latest".to_owned(),
            Position::Exact(sequence) => format!("after {sequence}"),
            Position::At(instant) => format!("at {}", instant.to_rfc3339()),
        }
    }

    /// A panic while the lock was held poisons it; the state stays usable.
    fn lock(&self) -> MutexGuard<'_, Joined> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl Healthcheck for WorkerReadiness {
    fn name(&self) -> &'static str {
        "reports-worker-readiness"
    }

    async fn check(&self) -> HealthcheckResult {
        let every_tenant_joined = self.every_tenant_joined(&self.lock());
        if every_tenant_joined {
            HealthcheckResult::healthy()
        } else {
            HealthcheckResult::unhealthy("waiting for every tenant consumer to join")
        }
    }
}

/// One tenant consumer's listener: reports its joins, its partition changes
/// and the positions it resumes from to the worker's [`WorkerReadiness`].
pub struct TenantReadiness {
    readiness: Arc<WorkerReadiness>,
    tenant: Uuid,
    group: ConsumerGroupId,
}

impl std::fmt::Debug for TenantReadiness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantReadiness")
            .field("tenant", &self.tenant)
            .field("group", &self.group)
            .finish_non_exhaustive()
    }
}

impl TenantReadiness {
    /// The partition numbers of `assigned`, ascending.
    fn partitions(assigned: &[AssignedPartition]) -> Vec<u32> {
        let mut partitions: Vec<u32> = assigned.iter().map(|each| each.partition).collect();
        partitions.sort_unstable();
        partitions
    }
}

#[async_trait]
impl ConsumerRuntimeListener for TenantReadiness {
    /// Runs on the consumer's task under the consumer's listener timeout:
    /// no await.
    async fn on_consumer_event(&self, event: &ConsumerRuntimeEvent) -> Result<(), ConsumerError> {
        match event {
            ConsumerRuntimeEvent::SubscriptionStarted { assigned, .. } => {
                self.readiness
                    .joined(self.tenant, self.group, Self::partitions(assigned));
            }
            ConsumerRuntimeEvent::AssignmentChanged { assigned, .. } => {
                self.readiness
                    .reassigned(self.tenant, self.group, Self::partitions(assigned));
            }
            ConsumerRuntimeEvent::OffsetLoaded {
                partition,
                position,
                ..
            } => self.readiness.resuming(self.tenant, *partition, position),
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "readiness_tests.rs"]
pub(super) mod readiness_tests;
