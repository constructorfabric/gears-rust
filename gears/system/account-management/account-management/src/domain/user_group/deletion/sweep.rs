//! The sweep over the deletions of user groups that no request goes on with:
//! the grant authority gave no answer in time, or the process ended on the way.
//!
//! The sweep asks again until it knows, however long that takes. It never gives
//! a deletion up and never takes a missing answer for a yes.
//!
//! Ending a deletion checks the stored one again. So two sweeps at once, or a
//! sweep beside the request, do no harm.

use std::collections::HashSet;
use std::sync::Arc;

use tokio::time::Instant;
use toolkit_macros::domain_model;

use super::model::{Attempt, DeletionOutcome, GroupDeletion, IDLE_AFTER};
use super::repo::GroupDeletionRepo;
use super::service::{UserGroupDeletionService, report_unfinished};
use crate::domain::error::UnfinishedChange;
use crate::domain::ports::metrics::{UserGroupDeletionMetricsPort, UserGroupDeletionSweepOutcome};
use crate::domain::util::attempt::{attempt, report_step, waiting_since};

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
                let what =
                    "user group deletions could not be counted, and their gauges are out of date";
                report_step(what, &err);
                return;
            }
        };
        self.metrics.user_group_deletions(backlog.unfinished);
        let age = waiting_since(backlog.oldest);
        self.metrics.user_group_deletion_oldest_unfinished(age);
    }

    /// One pass. It ends at `until` at the latest. What is left waits for a
    /// later pass, and so does a deletion that could not be decided.
    ///
    /// When somebody holds up the changes of a tenant, every other deletion of
    /// this tenant would wait as long as the first one, and the deletions of all
    /// other tenants with it. So they go behind the others without an attempt.
    pub async fn run(&self, until: Instant) {
        let unfinished = match self.deletions.unfinished(IDLE_AFTER, BATCH).await {
            Ok(unfinished) => unfinished,
            Err(err) => {
                report_step("unfinished user group deletions could not be read", &err);
                if !err.is_transient() {
                    self.count(UserGroupDeletionSweepOutcome::Broken);
                }
                return;
            }
        };
        let mut busy_tenants = HashSet::new();
        for deletion in unfinished {
            if Instant::now() >= until {
                return;
            }
            if busy_tenants.contains(&deletion.tenant_id) {
                self.put_last(&deletion).await;
                continue;
            }
            let outcome = match attempt(until, self.groups.finish(&deletion, None)).await {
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
                    if err.unfinished_change() == Some(UnfinishedChange::TenantBusy) {
                        busy_tenants.insert(deletion.tenant_id);
                    }
                    if err.is_transient() {
                        UserGroupDeletionSweepOutcome::Undecided
                    } else {
                        UserGroupDeletionSweepOutcome::Broken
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
