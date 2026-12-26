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

use std::sync::Arc;
use std::time::Duration;

use time::OffsetDateTime;
use tokio::time::Instant;
use toolkit_macros::domain_model;
use types_registry_sdk::PlatformTypesRegistryApi;

use crate::domain::error::DomainError;
use crate::domain::ports::metrics::{UserDeletionMetricsPort, UserDeletionSweepOutcome};
use crate::domain::system_actor::for_user_deletion_sweep;
use crate::domain::user::pending_deprovision::{
    DeletionPhase, PendingDeletion, PendingDeprovisionRepo, SETTLE_AFTER,
};
use crate::domain::user::point_read::UserPointRead;
use crate::domain::user::service::UserService;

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
                tracing::warn!(
                    target: "am.lifecycle",
                    error = %err.for_log(),
                    "user deletions could not be counted; their gauges are out of date"
                );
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
        let age = backlog.oldest_unfinished.map_or(Duration::ZERO, |began| {
            let age = OffsetDateTime::now_utc() - began;
            // Negative when the clock of the database is ahead.
            age.try_into().unwrap_or_default()
        });
        self.metrics.user_deletion_oldest_unfinished(age);
    }

    /// One pass. It ends at `until` at the latest. What is left waits for a
    /// later pass, and so does a deletion that failed.
    ///
    /// The phases run side by side, each with the whole time, so neither can use
    /// up the time of the other. Within one phase the deletions go one after the
    /// other. Both can wait for the hooks: a pending deletion whose user is gone
    /// goes on to them at once.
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
            Err(err) => tracing::warn!(
                target: "am.lifecycle",
                error = %err.for_log(),
                "records of finished user deletions could not be removed; a later pass tries again"
            ),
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
                tracing::warn!(
                    target: "am.lifecycle",
                    phase = phase.as_str(),
                    error = %err.for_log(),
                    "unfinished user deletions could not be read; a later pass tries again"
                );
                return;
            }
        };
        for deletion in unfinished {
            if Instant::now() >= until {
                return;
            }
            let settled = tokio::time::timeout_at(until, self.settle(&deletion)).await;
            let settled = settled.unwrap_or_else(|_elapsed| {
                Err(DomainError::service_unavailable(
                    "the sweep has reached its time limit",
                ))
            });
            let outcome = match settled {
                Ok(outcome) => outcome,
                Err(err) => {
                    report_unfinished(&deletion, &err);
                    self.put_last(&deletion).await;
                    if matches!(err, DomainError::Internal { .. }) {
                        UserDeletionSweepOutcome::Broken
                    } else {
                        UserDeletionSweepOutcome::Undecided
                    }
                }
            };
            self.metrics.user_deletion_sweep(outcome, 1);
        }
    }

    /// Go on with the deletion from where it stopped.
    async fn settle(
        &self,
        deletion: &PendingDeletion,
    ) -> Result<UserDeletionSweepOutcome, DomainError> {
        let PendingDeletion {
            tenant_id, user_id, ..
        } = *deletion;
        let ctx = for_user_deletion_sweep(tenant_id);
        if deletion.phase == DeletionPhase::Pending {
            let tenant = self
                .point_read
                .resolve_tenant_for_cleanup(&*self.types_registry, tenant_id)
                .await?;
            let user = self.point_read.find(&ctx, &tenant, user_id).await?;
            if user.is_some() {
                return self.withdraw(deletion).await;
            }
            let audit = Box::new(move || {
                tracing::info!(
                    target: "am.events",
                    event = "user_deprovision_confirmed",
                    tenant_id = %tenant_id,
                    user_id = %user_id,
                    actor = "system",
                    outcome = "ok",
                    "the identity provider does not have the user any more; the cleanup and the \
                     hooks follow"
                );
            });
            let confirmed = self.deletions.confirmed(tenant_id, user_id, None, audit);
            if confirmed.await?.completed {
                return Ok(UserDeletionSweepOutcome::Superseded);
            }
        }
        self.users.clean_up_after(&ctx, tenant_id, user_id).await?;
        // A request can have come to the end first. Then it has written the line.
        let audit = Box::new(move || {
            tracing::info!(
                target: "am.events",
                event = "user_deprovisioned",
                tenant_id = %tenant_id,
                user_id = %user_id,
                actor = "system",
                outcome = "ok",
                "am user deletion finished by the sweep"
            );
        });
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
        let (tenant_id, user_id) = (deletion.tenant_id, deletion.user_id);
        let audit = Box::new(move || {
            tracing::info!(
                target: "am.events",
                event = "user_deprovision_withdrawn",
                tenant_id = %tenant_id,
                user_id = %user_id,
                actor = "system",
                outcome = "ok",
                "the identity provider still has the user, so its deletion was forgotten"
            );
        });
        if !self.deletions.not_deleted(deletion, audit).await? {
            return Ok(UserDeletionSweepOutcome::Superseded);
        }
        Ok(UserDeletionSweepOutcome::Withdrawn)
    }

    /// The deletion failed. The others come first in the next pass.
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

/// Log why the deletion is not over. An internal error is an error in the log
/// too: it can be there again in every later pass, until somebody has looked at
/// it.
fn report_unfinished(deletion: &PendingDeletion, err: &DomainError) {
    let PendingDeletion {
        tenant_id, user_id, ..
    } = deletion;
    let phase = deletion.phase.as_str();
    let reason = err.for_log();
    if matches!(err, DomainError::Internal { .. }) {
        tracing::error!(
            target: "am.lifecycle",
            %tenant_id,
            %user_id,
            phase,
            error = %reason,
            "an unfinished user deletion has met an internal error; a later pass tries again, but \
             it can fail until somebody has repaired the cause"
        );
    } else {
        tracing::warn!(
            target: "am.lifecycle",
            %tenant_id,
            %user_id,
            phase,
            error = %reason,
            "an unfinished user deletion could not be finished; a later pass tries again"
        );
    }
}
