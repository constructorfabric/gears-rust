//! The background task that ends what was started and has stopped on the way.
//! These are the deletions of users, see [`crate::domain::user::retirement`], and
//! of user groups, see [`crate::domain::user_group::deletion`]. It also reports
//! links whose user is gone, see [`crate::domain::user_group::orphans`].
//!
//! Every replica runs the task, and a lease lets one of them work at a time. A
//! replica that loses the lease ends its pass. The other one may have begun
//! already, and that does no harm: every step checks its own record.
//!
//! A pass keeps the lease until all its parts are over. So a replica that runs
//! in another grant mode than the stored one, and can end no deletion of a
//! group, still keeps the others from it while its user part waits for the
//! identity provider. Therefore a replica that had the lease waits a whole
//! minute after its pass, however long that took, and the pass of another one
//! comes first.

use std::pin::Pin;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::time::{Instant, Interval, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::domain::user::retirement::UserDeletionSweep;
use crate::domain::user_group::deletion::sweep::UserGroupDeletionSweep;
use crate::domain::user_group::orphans::OrphanReport;
use crate::infra::lease::{CoordError, LeaseManager};

/// The key of the lease in `am_leases`.
pub const LEASE_KEY: &str = "retirement_sweep";

/// How long the others wait for a replica that has died during a pass.
#[allow(
    clippy::duration_suboptimal_units,
    reason = "from_mins is unstable on workspace MSRV; keep from_secs"
)]
const LEASE_TTL: Duration = Duration::from_secs(60);

#[allow(
    clippy::duration_suboptimal_units,
    reason = "from_mins is unstable on workspace MSRV; keep from_secs"
)]
const INTERVAL: Duration = Duration::from_secs(60);

/// How long a pass works. It leaves room for one deletion that uses up the time
/// of the Resource Group cleanup (60 s) and of a few hooks (30 s each), and a
/// provider that does not answer cannot hold the lease for longer.
#[allow(
    clippy::duration_suboptimal_units,
    reason = "from_mins is unstable on workspace MSRV; keep from_secs"
)]
const PASS_LIMIT: Duration = Duration::from_secs(180);

/// What a pass has left after [`PASS_LIMIT`] to put the last record behind the
/// others. It is as long as a change waits at most for its turn and then for the
/// row of the tenant. After that the pass is cut off: with a part that never
/// ends it would keep the lease for ever, and no replica could sweep.
const GRACE: Duration = Duration::from_secs(20);

/// The longest report of links without a user in a pass. A pass is over when all
/// its parts are. So the report must be over before the next pass is due:
/// otherwise a provider that does not answer would hold up the deletions.
const REPORT_LIMIT: Duration = Duration::from_secs(30);

const _: () = assert!(REPORT_LIMIT.as_secs() < INTERVAL.as_secs());

/// How long the counts for the gauges may take before the log says that the
/// gauges are out of date.
const COUNT_LIMIT: Duration = Duration::from_secs(10);

/// See the module docs.
pub struct RetirementSweep {
    user_deletions: UserDeletionSweep,
    group_deletions: UserGroupDeletionSweep,
    orphans: OrphanReport,
    leases: LeaseManager,
}

impl RetirementSweep {
    #[must_use]
    pub fn new(
        user_deletions: UserDeletionSweep,
        group_deletions: UserGroupDeletionSweep,
        orphans: OrphanReport,
        leases: LeaseManager,
    ) -> Self {
        Self {
            user_deletions,
            group_deletions,
            orphans,
            leases,
        }
    }

    /// Sweep and refresh the gauges once a minute until `stop`. The two do not
    /// wait for each other.
    pub async fn run(&self, stop: &CancellationToken) {
        tokio::join!(Box::pin(self.sweep(stop)), Box::pin(self.count(stop)));
    }

    async fn sweep(&self, stop: &CancellationToken) {
        let mut interval = once_a_minute();
        while stop.run_until_cancelled(interval.tick()).await.is_some() {
            if self.pass(stop).await {
                // A tick that was due during a long pass would come at once, and
                // then no other replica would ever find the lease free.
                interval.reset();
            }
        }
    }

    /// Every replica reports, also without the lease: a gauge that only the
    /// holder refreshes would keep its last value elsewhere.
    async fn count(&self, stop: &CancellationToken) {
        let mut interval = once_a_minute();
        while stop.run_until_cancelled(interval.tick()).await.is_some() {
            stop.run_until_cancelled(self.report()).await;
        }
    }

    /// Ask for the counts, and wait for the answer however long it takes.
    ///
    /// The database goes on with a read that nobody waits for, and its connection
    /// comes back only when somebody takes the answer. So the question is neither
    /// given up nor left alone, and there is one at a time. Otherwise the counts
    /// could take the connections that authorization needs.
    async fn report(&self) {
        let counts = async {
            tokio::join!(self.user_deletions.report(), self.group_deletions.report());
        };
        let mut counts = std::pin::pin!(counts);
        if tokio::time::timeout(COUNT_LIMIT, &mut counts)
            .await
            .is_err()
        {
            tracing::warn!(
                target: "am.lifecycle",
                "the unfinished deletions could not be counted in time; their gauges are out of \
                 date until the database answers"
            );
            counts.await;
        }
    }

    /// One pass, unless another replica is at it. On `stop` it ends at once and
    /// releases the lease, so that a restarted process need not wait for it.
    ///
    /// Returns whether this replica had the lease.
    pub async fn pass(&self, stop: &CancellationToken) -> bool {
        let work = stop.run_until_cancelled(self.parts());
        match self
            .leases
            .run_exclusively(LEASE_KEY, LEASE_TTL, work)
            .await
        {
            Ok(_done_or_stopped) => true,
            Err(CoordError::LeaseHeld) => {
                tracing::debug!(target: "am.lifecycle", "another replica is sweeping");
                false
            }
            Err(err) => {
                tracing::warn!(
                    target: "am.lifecycle",
                    error = %err,
                    "the retirement sweep did not run to its end; the next pass goes on"
                );
                matches!(err, CoordError::LeaseLost)
            }
        }
    }

    /// Every kind of unfinished work is one part of a pass and has its whole
    /// time, so that none can hold up another.
    async fn parts(&self) {
        let now = Instant::now();
        let until = now + PASS_LIMIT;
        let running = Mutex::new(Vec::new());
        let parts = async {
            tokio::join!(
                part(
                    &running,
                    "user deletions",
                    Box::pin(self.user_deletions.run(until))
                ),
                part(
                    &running,
                    "user group deletions",
                    Box::pin(self.group_deletions.run(until))
                ),
                part(
                    &running,
                    "members without a user",
                    Box::pin(self.orphans.run(now + REPORT_LIMIT))
                ),
            )
        };
        if tokio::time::timeout_at(until + GRACE, parts).await.is_err() {
            tracing::warn!(
                target: "am.lifecycle",
                cut_off = ?*running.lock(),
                "a pass of the retirement sweep did not end in time and was cut off; a later one \
                 goes on"
            );
        }
    }
}

/// A tick at once, and the next ones a minute after each other at least.
fn once_a_minute() -> Interval {
    let mut interval = tokio::time::interval(INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    interval
}

/// Do the `work` of a part. Its name is among the `running` ones until then.
async fn part(
    running: &Mutex<Vec<&'static str>>,
    name: &'static str,
    work: Pin<Box<dyn Future<Output = ()> + Send + '_>>,
) {
    running.lock().push(name);
    work.await;
    running.lock().retain(|other| *other != name);
}
