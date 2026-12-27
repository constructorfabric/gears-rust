//! The sweep over the user deletions that nobody goes on with: the answer of
//! the provider got lost, a hook failed, or the process ended on the way.
//!
//! * [`DeletionPhase::Completed`]: remove the record when no addition that
//!   began before the deletion can commit any more.
//! * [`DeletionPhase::Confirmed`]: the user is gone. Repeat the Resource Group
//!   cleanup and the hooks until they succeed, however long it takes.
//! * [`DeletionPhase::Pending`]: ask the provider for the user. If it is gone,
//!   do everything that follows. If it still exists, the deletion did not
//!   happen and is forgotten. A failed read says nothing, so the record stays.
//!
//! The sweep never asks the provider to delete a user. An administrator who got
//! an error may have changed their mind.
//!
//! Every change of a record checks the record again. So two sweeps at once, or
//! a sweep beside a repeated request, do no harm.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use tokio::time::Instant;
use toolkit_macros::domain_model;
use types_registry_sdk::PlatformTypesRegistryApi;
use uuid::Uuid;

use crate::domain::error::{DomainError, UnfinishedChange};
use crate::domain::ports::metrics::{UserDeletionMetricsPort, UserDeletionSweepOutcome};
use crate::domain::system_actor::for_user_deletion_sweep;
use crate::domain::tenant::TenantContext;
use crate::domain::user::audit;
use crate::domain::user::pending_deprovision::{
    Confirmation, DeletionPhase, PendingDeletion, PendingDeprovisionRepo, SETTLE_AFTER,
};
use crate::domain::user::point_read::{PointReadFailure, UserPointRead};
use crate::domain::user::service::UserService;
use crate::domain::util::attempt::{attempt, report_step, waiting_since};

/// The most deletions of one phase that a pass goes on with.
const SETTLED_BATCH: u64 = 100;

/// The most records of finished deletions that a pass removes.
const EXPIRED_BATCH: u64 = 1_000;

/// See the module docs.
#[domain_model]
pub struct UserDeletionSweep {
    users: Arc<UserService>,
    deletions: Arc<dyn PendingDeprovisionRepo>,
    point_read: UserPointRead,
    /// Resolves the type of a tenant for AM itself: there is no caller.
    types_registry: Arc<dyn PlatformTypesRegistryApi>,
    metrics: Arc<dyn UserDeletionMetricsPort>,
}

impl UserDeletionSweep {
    /// `deletions` are the records that `users` writes.
    #[must_use]
    pub fn new(
        users: Arc<UserService>,
        deletions: Arc<dyn PendingDeprovisionRepo>,
        point_read: UserPointRead,
        types_registry: Arc<dyn PlatformTypesRegistryApi>,
        metrics: Arc<dyn UserDeletionMetricsPort>,
    ) -> Self {
        Self {
            users,
            deletions,
            point_read,
            types_registry,
            metrics,
        }
    }

    /// Refresh the gauges.
    pub async fn report(&self) {
        let backlog = match self.deletions.backlog().await {
            Ok(backlog) => backlog,
            Err(err) => {
                let what = "user deletions could not be counted, and their gauges are out of date";
                report_step(what, &err);
                return;
            }
        };
        for (phase, count) in [
            (DeletionPhase::Pending, backlog.pending),
            (DeletionPhase::Confirmed, backlog.confirmed),
            (DeletionPhase::Completed, backlog.completed),
        ] {
            self.metrics.user_deletions(phase, count);
        }
        let age = waiting_since(backlog.oldest_unfinished);
        self.metrics.user_deletion_oldest_unfinished(age);
    }

    /// One pass. It ends at `until` at the latest. What is left waits for a
    /// later pass, and so does a deletion that failed.
    ///
    /// The phases run side by side, each with the whole time, so neither can use
    /// up the time of the other. Within one phase the deletions go one after the
    /// other. Both can wait for the hooks: a pending deletion whose user is gone
    /// goes on to them at once.
    ///
    /// When somebody holds up the changes of a tenant, every other deletion of this
    /// tenant would wait as long as the first one, and the deletions of all other
    /// tenants with it. So they go behind the others without an attempt.
    pub async fn run(&self, until: Instant) {
        self.remove_expired().await;
        tokio::join!(
            self.settle_all(DeletionPhase::Confirmed, until),
            self.settle_all(DeletionPhase::Pending, until),
        );
    }

    async fn remove_expired(&self) {
        match self.deletions.delete_expired(EXPIRED_BATCH).await {
            Ok(0) => {}
            Ok(expired) => {
                let outcome = UserDeletionSweepOutcome::Expired;
                self.metrics.user_deletion_sweep(outcome, expired);
            }
            Err(err) => {
                let what = "records of finished user deletions could not be removed";
                report_step(what, &err);
            }
        }
    }

    async fn settle_all(&self, phase: DeletionPhase, until: Instant) {
        let unfinished = self
            .deletions
            .unfinished(phase, SETTLE_AFTER, SETTLED_BATCH)
            .await;
        let unfinished = match unfinished {
            Ok(unfinished) => unfinished,
            Err(err) => {
                let what = match phase {
                    DeletionPhase::Pending => "pending user deletions could not be read",
                    _ => "confirmed user deletions could not be read",
                };
                report_step(what, &err);
                if !err.is_transient() {
                    let outcome = UserDeletionSweepOutcome::Broken;
                    self.metrics.user_deletion_sweep(outcome, 1);
                }
                return;
            }
        };
        // After an outage of the provider most deletions belong to few tenants.
        let mut tenants = HashMap::new();
        let mut busy_tenants = HashSet::new();
        for deletion in unfinished {
            if Instant::now() >= until {
                return;
            }
            if busy_tenants.contains(&deletion.tenant_id) {
                self.put_last(&deletion).await;
                continue;
            }
            let outcome = match attempt(until, self.settle(&deletion, &mut tenants)).await {
                Ok(outcome) => outcome,
                Err(err) => {
                    report_unfinished(&deletion, &err);
                    self.put_last(&deletion).await;
                    if err.unfinished_change() == Some(UnfinishedChange::TenantBusy) {
                        busy_tenants.insert(deletion.tenant_id);
                    }
                    if err.is_transient() {
                        UserDeletionSweepOutcome::Undecided
                    } else {
                        UserDeletionSweepOutcome::Broken
                    }
                }
            };
            self.metrics.user_deletion_sweep(outcome, 1);
        }
    }

    /// Go on with the deletion from where it stopped. `tenants` are those that the
    /// pass knows already.
    async fn settle(
        &self,
        deletion: &PendingDeletion,
        tenants: &mut HashMap<Uuid, TenantContext>,
    ) -> Result<UserDeletionSweepOutcome, DomainError> {
        let PendingDeletion {
            tenant_id, user_id, ..
        } = *deletion;
        let ctx = for_user_deletion_sweep(tenant_id);
        let line = |event, text| {
            audit::line(
                event,
                tenant_id,
                user_id,
                deletion.requested_by.clone(),
                text,
            )
        };
        if deletion.phase == DeletionPhase::Pending {
            let tenant = match tenants.entry(tenant_id) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(new) => {
                    let tenant = self
                        .point_read
                        .resolve_tenant_for_cleanup(&*self.types_registry, tenant_id);
                    match tenant.await {
                        Ok(tenant) => new.insert(tenant),
                        // The tenant was deleted since the pass has read its records.
                        // They go with it.
                        Err(DomainError::NotFound { .. } | DomainError::TenantNotActive { .. }) => {
                            return Ok(UserDeletionSweepOutcome::Superseded);
                        }
                        Err(err) => return Err(err),
                    }
                }
            };
            // `report_unfinished` leaves the line about a failure.
            let user = self.point_read.read(&ctx, tenant, user_id).await;
            let user = user.map_err(PointReadFailure::into_error)?;
            if user.is_some() {
                return self.withdraw(deletion).await;
            }
            let audit = line(
                audit::CONFIRMED,
                "the identity provider does not have the user any more; the cleanup and the hooks \
                 follow",
            );
            let requested_by = deletion.requested_by.clone();
            let confirmed = self
                .deletions
                .confirmed(tenant_id, user_id, requested_by, audit);
            if confirmed.await? == Confirmation::CompletedBefore {
                return Ok(UserDeletionSweepOutcome::Superseded);
            }
        }
        self.users.clean_up_after(&ctx, tenant_id, user_id).await?;
        // A request can have come to the end first. Then it has written the line.
        let audit = line(
            audit::DEPROVISIONED,
            "am user deletion finished by the sweep",
        );
        if !self.deletions.completed(tenant_id, user_id, audit).await? {
            return Ok(UserDeletionSweepOutcome::Superseded);
        }
        Ok(UserDeletionSweepOutcome::Finished)
    }

    /// The user still exists.
    async fn withdraw(
        &self,
        deletion: &PendingDeletion,
    ) -> Result<UserDeletionSweepOutcome, DomainError> {
        let audit = audit::line(
            audit::WITHDRAWN,
            deletion.tenant_id,
            deletion.user_id,
            deletion.requested_by.clone(),
            "the identity provider still has the user, so the sweep has forgotten its deletion",
        );
        if !self.deletions.not_deleted(deletion, audit).await? {
            return Ok(UserDeletionSweepOutcome::Superseded);
        }
        Ok(UserDeletionSweepOutcome::Withdrawn)
    }

    /// Nothing was decided. The others come first in the next pass.
    async fn put_last(&self, deletion: &PendingDeletion) {
        if let Err(err) = self.deletions.postpone(deletion).await {
            tracing::warn!(
                target: "am.lifecycle",
                tenant_id = %deletion.tenant_id,
                user_id = %deletion.user_id,
                error = %err.for_log(),
                "an unfinished user deletion could not be put behind the others"
            );
        }
    }
}

/// Log why the deletion is not over. What a later pass meets again is an error in
/// the log too, until somebody has looked at it.
fn report_unfinished(deletion: &PendingDeletion, err: &DomainError) {
    let PendingDeletion {
        tenant_id, user_id, ..
    } = deletion;
    let phase = deletion.phase.as_str();
    let reason = err.for_log();
    if err.is_transient() {
        tracing::warn!(
            target: "am.lifecycle",
            %tenant_id,
            %user_id,
            phase,
            error = %reason,
            "an unfinished user deletion could not be finished; a later pass tries again"
        );
    } else {
        tracing::error!(
            target: "am.lifecycle",
            %tenant_id,
            %user_id,
            phase,
            error = %reason,
            "an unfinished user deletion cannot be finished; a later pass tries again, but it can \
             fail until somebody has repaired the cause"
        );
    }
}
