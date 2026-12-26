//! The sweep over the deletions of user groups that no request goes on with:
//! the grant authority gave no answer in time, or the process ended on the way.
//!
//! The sweep asks again until it knows, however long that takes. It never gives
//! a deletion up and never takes a missing answer for a yes.
//!
//! Ending a deletion checks the stored one again. So two sweeps at once, or a
//! sweep beside the request, do no harm.

use std::sync::Arc;
use std::time::Duration;

use time::OffsetDateTime;
use tokio::time::Instant;
use toolkit_macros::domain_model;

use super::model::{Attempt, DeletionOutcome, GroupDeletion, IDLE_AFTER};
use super::repo::GroupDeletionRepo;
use super::service::{UserGroupDeletionService, report_unfinished};
use crate::domain::error::DomainError;
use crate::domain::ports::metrics::{UserGroupDeletionMetricsPort, UserGroupDeletionSweepOutcome};

/// The most deletions that a pass goes on with.
const BATCH: u64 = 100;

/// See the module docs.
#[domain_model]
pub struct UserGroupDeletionSweep {
    groups: Arc<UserGroupDeletionService>,
    deletions: Arc<dyn GroupDeletionRepo>,
    metrics: Arc<dyn UserGroupDeletionMetricsPort>,
}

impl UserGroupDeletionSweep {
    /// `deletions` are the ones that `groups` stores.
    #[must_use]
    pub fn new(
        groups: Arc<UserGroupDeletionService>,
        deletions: Arc<dyn GroupDeletionRepo>,
        metrics: Arc<dyn UserGroupDeletionMetricsPort>,
    ) -> Self {
        Self {
            groups,
            deletions,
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
                    "user group deletions could not be counted; their gauges are out of date"
                );
                return;
            }
        };
        self.metrics.user_group_deletions(backlog.unfinished);
        let age = backlog.oldest.map_or(Duration::ZERO, |began| {
            let age = OffsetDateTime::now_utc() - began;
            // Negative when the clock of the database is ahead.
            age.try_into().unwrap_or_default()
        });
        self.metrics.user_group_deletion_oldest_unfinished(age);
    }

    /// One pass. It ends at `until` at the latest. What is left waits for a
    /// later pass, and so does a deletion that could not be decided.
    pub async fn run(&self, until: Instant) {
        let unfinished = match self.deletions.unfinished(IDLE_AFTER, BATCH).await {
            Ok(unfinished) => unfinished,
            Err(err) => {
                tracing::warn!(
                    target: "am.lifecycle",
                    error = %err.for_log(),
                    "unfinished user group deletions could not be read; a later pass tries again"
                );
                return;
            }
        };
        for deletion in unfinished {
            if Instant::now() >= until {
                return;
            }
            let attempt = tokio::time::timeout_at(until, self.groups.finish(&deletion, None)).await;
            let attempt = attempt.unwrap_or_else(|_elapsed| {
                Err(DomainError::service_unavailable(
                    "the sweep has reached its time limit",
                ))
            });
            let outcome = match attempt {
                Ok(Attempt::Ended {
                    outcome,
                    by_this_attempt: true,
                }) => match outcome {
                    DeletionOutcome::Blocked => UserGroupDeletionSweepOutcome::Blocked,
                    DeletionOutcome::Deleted => UserGroupDeletionSweepOutcome::Deleted,
                },
                Ok(Attempt::Ended { .. }) => UserGroupDeletionSweepOutcome::Superseded,
                Ok(Attempt::OtherMode(stored)) => {
                    // It is the same for all others, and one line says it.
                    self.groups.report_other_mode(stored, deletion.tenant_id);
                    self.count(UserGroupDeletionSweepOutcome::Undecided);
                    return;
                }
                Err(err) => {
                    report_unfinished(&deletion, &err);
                    self.put_last(&deletion).await;
                    if matches!(err, DomainError::Internal { .. }) {
                        UserGroupDeletionSweepOutcome::Broken
                    } else {
                        UserGroupDeletionSweepOutcome::Undecided
                    }
                }
            };
            self.count(outcome);
        }
    }

    fn count(&self, outcome: UserGroupDeletionSweepOutcome) {
        self.metrics.user_group_deletion_sweep(outcome);
    }

    /// Nothing was decided. The others come first in the next pass.
    async fn put_last(&self, deletion: &GroupDeletion) {
        if let Err(err) = self.deletions.postpone(deletion).await {
            tracing::warn!(
                target: "am.lifecycle",
                tenant_id = %deletion.tenant_id,
                operation_id = %deletion.operation_id,
                error = %err.for_log(),
                "an unfinished user group deletion could not be put behind the others"
            );
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "sweep_tests.rs"]
mod sweep_tests;
