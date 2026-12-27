//! A user is deleted: through the service, the sweep and the store, beside
//! additions to user groups. The scenarios run on `SQLite` and on Postgres.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use account_management::domain::error::DomainError;
use account_management::domain::ports::metrics::{NoopMetrics, RetirementMetricsPort};
use account_management::domain::principal_lifecycle::PrincipalLifecycleNotifier;
use account_management::domain::user::pending_deprovision::DeletionPhase::{Completed, Pending};
use account_management::domain::user::pending_deprovision::{PendingDeprovisionRepo, SETTLE_AFTER};
use account_management::domain::user::point_read::UserPointRead;
use account_management::domain::user::retirement::UserDeletionSweep;
use account_management::domain::user::service::UserService;
use account_management::domain::user_group::membership::model::AdmissionLimits;
use account_management::domain::user_group::orphans::OrphanReport;
use account_management::infra::lease::LeaseManager;
use account_management::infra::retirement::RetirementSweep;
use account_management_sdk::{PrincipalLifecycleEvent, PrincipalLifecycleHookError};
use async_trait::async_trait;
use tokio::sync::Barrier;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::groups::committed_events;
use super::membership::{ADMIN, Members, Settings, assert_conflict, assert_fresh};
use super::{
    ACTIVE, Harness, SUSPENDED, ctx_for_with_subject, mock_enforcer, types_registry_for_users,
};

/// The hook of another gear. It writes down whose links it still finds.
struct Hook {
    m: Members,
    groups: Vec<Uuid>,
    found: Mutex<Vec<Vec<Uuid>>>,
}

#[async_trait]
impl PrincipalLifecycleNotifier for Hook {
    async fn notify(
        &self,
        _ctx: &SecurityContext,
        _event: &PrincipalLifecycleEvent,
    ) -> Result<(), PrincipalLifecycleHookError> {
        let mut found = Vec::new();
        for group in &self.groups {
            found.extend(self.m.of(*group).await);
        }
        self.found.lock().unwrap().push(found);
        Ok(())
    }
}

impl Members {
    pub fn user_service(&self) -> UserService {
        UserService::new(
            Arc::clone(&self.harness.repo) as _,
            Arc::clone(&self.idp) as _,
            types_registry_for_users(),
            mock_enforcer(),
            Arc::new(self.deletions()),
        )
    }

    /// The request of an administrator.
    async fn delete_user(&self, user: Uuid) -> Result<(), DomainError> {
        let ctx = ctx_for_with_subject(self.tenant, ADMIN);
        let users = self.user_service();
        users.delete_user(&ctx, self.tenant, user).await
    }

    fn user_deletion_sweep(&self) -> UserDeletionSweep {
        self.user_deletion_sweep_over(Arc::new(self.deletions()))
    }

    fn user_deletion_sweep_over(
        &self,
        deletions: Arc<dyn PendingDeprovisionRepo>,
    ) -> UserDeletionSweep {
        let point_read = UserPointRead::new(
            Arc::clone(&self.harness.repo) as _,
            Arc::clone(&self.idp) as _,
            types_registry_for_users(),
        );
        UserDeletionSweep::new(
            Arc::new(self.user_service()),
            deletions,
            point_read,
            types_registry_for_users(),
            Arc::new(NoopMetrics),
        )
    }

    /// A replica whose sweep finds the records of user deletions in `deletions`.
    pub fn replica(&self, deletions: Arc<dyn PendingDeprovisionRepo>) -> RetirementSweep {
        let leases = LeaseManager::new(self.harness.provider.db());
        self.replica_with(deletions, leases, Arc::new(NoopMetrics))
    }

    /// As [`Self::replica`], for a test about the lease or about how a pass ends.
    pub fn replica_with(
        &self,
        deletions: Arc<dyn PendingDeprovisionRepo>,
        leases: LeaseManager,
        metrics: Arc<dyn RetirementMetricsPort>,
    ) -> RetirementSweep {
        RetirementSweep::new(
            self.user_deletion_sweep_over(deletions),
            self.group_deletion_sweep(),
            self.no_orphan_report(),
            leases,
            metrics,
        )
    }

    /// One pass of a replica.
    pub async fn sweep(&self) {
        self.sweep_until(&CancellationToken::new()).await;
    }

    pub async fn sweep_until(&self, stop: &CancellationToken) {
        self.sweep_with(self.no_orphan_report(), stop).await;
    }

    pub async fn sweep_with(&self, orphans: OrphanReport, stop: &CancellationToken) {
        let leases = LeaseManager::new(self.harness.provider.db());
        let sweep = RetirementSweep::new(
            self.user_deletion_sweep(),
            self.group_deletion_sweep(),
            orphans,
            leases,
            Arc::new(NoopMetrics),
        );
        sweep.pass(stop).await;
    }

    /// One pass after the deletion of this user has stood still long enough.
    pub async fn sweep_later(&self, user: Uuid) {
        self.age_deletion(user, SETTLE_AFTER).await;
        self.sweep().await;
    }

    /// The groups that events say the user has left, and by whom. `None` is AM.
    async fn left(&self, user: Uuid) -> Vec<(Uuid, Option<Uuid>)> {
        let (provider, outbox) = (&self.harness.provider, &self.harness.outbox);
        let events = committed_events(provider, outbox, self.tenant).await;
        let events = events
            .into_iter()
            .filter(|event| event.operation == "member_removed" && event.user_id == Some(user));
        let left = events.map(|event| {
            let actor = event.actor.map(|actor| actor.subject_id);
            (event.group_id.expect("a group"), actor)
        });
        left.collect()
    }
}

/// One test per scenario. `$setup` is a function that returns the harness of a
/// new database and whatever must live as long as the database.
macro_rules! user_retirement_scenarios {
    ($setup:path) => {
        user_retirement_scenarios! { $setup =>
            hooks_hear_of_a_deletion_after_the_links_are_gone
            a_deletion_that_ends_during_an_addition_stops_it
            an_addition_does_not_outlive_the_record_of_a_deletion
            a_lost_answer_about_a_deleted_user_removes_the_links_later
            a_lost_answer_about_a_present_user_is_forgotten_later
            records_of_the_previous_release_are_settled
            a_deletion_ends_in_a_tenant_that_was_suspended_on_the_way
            one_replica_sweeps_at_a_time
            a_replica_that_stops_leaves_its_pass_to_the_next_one
            two_sweeps_at_once_do_no_harm
        }
    };
    ($setup:path => $($scenario:ident)+) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn $scenario() {
                let (harness, _database) = $setup().await;
                crate::common::user_retirement::$scenario(harness).await;
            }
        )+
    };
}

pub async fn hooks_hear_of_a_deletion_after_the_links_are_gone(harness: Harness) {
    let m = Members::new(harness).await;
    let groups = vec![m.group().await, m.group().await];
    let user = m.user();
    for group in &groups {
        assert_fresh(m.add(*group, user).await);
    }
    let hook = Arc::new(Hook {
        m: m.clone(),
        groups: groups.clone(),
        found: Mutex::default(),
    });
    let users = m
        .user_service()
        .with_principal_lifecycle(Arc::clone(&hook) as _);

    let ctx = ctx_for_with_subject(m.tenant, ADMIN);
    let deleted = users.delete_user(&ctx, m.tenant, user).await;

    deleted.expect("deleted");
    assert_eq!(*hook.found.lock().unwrap(), [Vec::<Uuid>::new()]);
    let mut left = m.left(user).await;
    left.sort_unstable();
    let mut expected: Vec<_> = groups.into_iter().map(|id| (id, Some(ADMIN))).collect();
    expected.sort_unstable();
    assert_eq!(left, expected);
}

/// The whole deletion happens after the addition has seen that there is none,
/// and before its commit. The addition would store a link to nobody.
pub async fn a_deletion_that_ends_during_an_addition_stops_it(harness: Harness) {
    let m = Members::new(harness).await;
    let group = m.group().await;
    for the_authority_has_decided in [false, true] {
        let user = m.user();
        let elsewhere = m.clone();
        let deletion = async move {
            elsewhere.delete_user(user).await.expect("deleted");
        };
        if the_authority_has_decided {
            m.authority.meanwhile(deletion);
        } else {
            m.idp.meanwhile(deletion);
        }

        let added = m.add(group, user).await;

        assert_conflict(added, "USER_DELETION_PENDING");
        assert!(m.of(group).await.is_empty());
        assert_eq!(m.deletion_phase(user).await, Some(Completed));
    }
}

/// The record of the deletion does not stay for ever. When it goes, an addition
/// from before the deletion is past its deadline.
pub async fn an_addition_does_not_outlive_the_record_of_a_deletion(harness: Harness) {
    const LIFETIME: Duration = Duration::from_millis(100);
    let settings = Settings {
        limits: AdmissionLimits {
            lifetime: LIFETIME.try_into().expect("a short time"),
            ..AdmissionLimits::new(200)
        },
        ..Settings::default()
    };
    let m = Members::with(harness, settings).await;
    let (group, user) = (m.group().await, m.user());
    let elsewhere = m.clone();
    m.idp.meanwhile(async move {
        elsewhere.delete_user(user).await.expect("deleted");
        elsewhere.sweep_later(user).await;
        assert_eq!(elsewhere.deletion(user).await, None, "it has expired");
        // The five minutes contain the lifetime of every addition.
        tokio::time::sleep(2 * LIFETIME).await;
    });

    let added = m.add(group, user).await;

    assert_conflict(added, "GROUP_CHANGED");
    assert!(m.of(group).await.is_empty());
}

/// The administrator got no answer, and the process ended. Nobody repeats the
/// request.
struct LostAnswer {
    m: Members,
    user: Uuid,
    /// The user is in this group,
    group: Uuid,
    /// was removed from this one meanwhile,
    left: Uuid,
    /// and could not be added to this one.
    other: Uuid,
}

impl LostAnswer {
    async fn new(harness: Harness, deleted: bool) -> Self {
        let m = Members::new(harness).await;
        let (group, left, other) = (m.group().await, m.group().await, m.group().await);
        let user = m.user();
        for group in [group, left] {
            assert_fresh(m.add(group, user).await);
        }
        m.idp.lose_next_answer(deleted);
        m.delete_user(user).await.expect_err("nobody knows");

        assert_eq!(m.of(group).await, [user], "access is not cut");
        assert_conflict(m.add(other, user).await, "USER_DELETION_PENDING");
        assert_fresh(m.remove(left, user).await);

        let m = m.restarted(m.settings.mode).await;
        m.sweep().await;
        assert_eq!(m.deletion_phase(user).await, Some(Pending), "too early");
        Self {
            m,
            user,
            group,
            left,
            other,
        }
    }
}

pub async fn a_lost_answer_about_a_deleted_user_removes_the_links_later(harness: Harness) {
    let LostAnswer {
        m,
        user,
        group,
        left,
        other,
    } = LostAnswer::new(harness, true).await;

    m.sweep_later(user).await;

    assert_eq!(m.deletion_phase(user).await, Some(Completed));
    assert!(m.of(group).await.is_empty());
    assert_conflict(m.add(other, user).await, "USER_DELETION_PENDING");
    // The sweep has found it out, for the person who asked.
    let expected = [(left, Some(ADMIN)), (group, Some(ADMIN))];
    assert_eq!(m.left(user).await, expected);
    assert_eq!(m.idp.deletions(), 1, "AM asks only once");
}

pub async fn a_lost_answer_about_a_present_user_is_forgotten_later(harness: Harness) {
    let LostAnswer {
        m,
        user,
        group,
        left,
        other,
    } = LostAnswer::new(harness, false).await;

    m.sweep_later(user).await;

    assert_eq!(m.deletion(user).await, None);
    assert_eq!(m.of(group).await, [user]);
    assert_fresh(m.add(other, user).await);
    assert_eq!(m.left(user).await, [(left, Some(ADMIN))]);
    assert_eq!(m.idp.deletions(), 1, "AM asks only once");
}

/// Such a record can be months old and belong to a deletion that the provider
/// refused. The upgrade must not delete that user.
pub async fn records_of_the_previous_release_are_settled(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, other) = (m.group().await, m.group().await);
    let (present, gone) = (m.user(), m.user());
    for user in [present, gone] {
        assert_fresh(m.add(group, user).await);
        m.record_like_the_previous_release(user).await;
        m.age_deletion(user, SETTLE_AFTER).await;
    }
    m.idp.delete(m.tenant, gone);

    m.sweep().await;

    assert_eq!(m.of(group).await, [present]);
    assert_eq!(m.deletion(present).await, None);
    assert_fresh(m.add(other, present).await);
    assert_eq!(m.deletion_phase(gone).await, Some(Completed));
    assert_eq!(m.left(gone).await, [(group, None)]);
    assert_eq!(m.idp.deletions(), 0);
}

pub async fn a_deletion_ends_in_a_tenant_that_was_suspended_on_the_way(harness: Harness) {
    let m = Members::new(harness).await;
    let group = m.group().await;
    for lost in [false, true] {
        let user = m.user();
        assert_fresh(m.add(group, user).await);
        if lost {
            m.idp.lose_next_answer(true);
        }
        let elsewhere = m.clone();
        m.idp.during_deletion(async move {
            elsewhere.set_status(elsewhere.tenant, SUSPENDED).await;
        });

        let answer = m.delete_user(user).await;

        assert_eq!(answer.is_ok(), !lost, "{answer:?}");
        if lost {
            m.sweep_later(user).await;
        }
        assert_eq!(m.deletion_phase(user).await, Some(Completed), "{lost}");
        assert!(m.of(group).await.is_empty(), "{lost}");
        m.set_status(m.tenant, ACTIVE).await;
    }
}

/// While one replica waits for the provider, another one starts its pass.
pub async fn one_replica_sweeps_at_a_time(harness: Harness) {
    let m = Members::new(harness).await;
    let users = [m.user(), m.user()];
    for user in users {
        m.start_user_deletion(user).await;
        m.age_deletion(user, SETTLE_AFTER).await;
    }
    let another = m.clone();
    m.idp.meanwhile(async move {
        let reads = another.idp.reads();
        another.sweep().await;
        assert_eq!(another.idp.reads(), reads, "it leaves everything alone");
    });

    m.sweep().await;

    assert_eq!(m.idp.reads(), 2);
    for user in users {
        assert_eq!(m.deletion(user).await, None);
        // The lease is free again.
        m.start_user_deletion(user).await;
        m.sweep_later(user).await;
        assert_eq!(m.deletion(user).await, None);
    }
}

/// The process gets its stop while the provider does not answer.
pub async fn a_replica_that_stops_leaves_its_pass_to_the_next_one(harness: Harness) {
    let m = Members::new(harness).await;
    let user = m.user();
    m.start_user_deletion(user).await;
    m.age_deletion(user, SETTLE_AFTER).await;
    let stop = CancellationToken::new();
    let stopping = stop.clone();
    m.idp.meanwhile(async move {
        stopping.cancel();
        std::future::pending::<()>().await;
    });

    m.sweep_until(&stop).await;
    assert_eq!(m.deletion_phase(user).await, Some(Pending));

    // It has not kept the lease, and the deletion is still due.
    m.sweep().await;
    assert_eq!(m.deletion(user).await, None);
}

/// A replica that has lost its lease does not know it at once.
pub async fn two_sweeps_at_once_do_no_harm(harness: Harness) {
    let m = Members::new(harness).await;
    let group = m.group().await;
    for gone in [true, false] {
        let user = m.user();
        assert_fresh(m.add(group, user).await);
        m.start_user_deletion(user).await;
        m.age_deletion(user, SETTLE_AFTER).await;
        if gone {
            m.idp.delete(m.tenant, user);
        }
        // Both have the record and wait for the provider.
        let both_wait = Arc::new(Barrier::new(2));
        for _ in 0..2 {
            let both_wait = Arc::clone(&both_wait);
            m.idp.meanwhile(async move {
                both_wait.wait().await;
            });
        }
        let (one, two) = (m.user_deletion_sweep(), m.user_deletion_sweep());
        let until = Instant::now() + Duration::from_secs(60);

        tokio::join!(one.run(until), two.run(until));

        assert_eq!(m.deletion_phase(user).await, gone.then_some(Completed));
        let (members, left) = if gone {
            (Vec::new(), vec![(group, Some(ADMIN))])
        } else {
            (vec![user], Vec::new())
        };
        assert_eq!(m.of(group).await, members);
        assert_eq!(m.left(user).await, left, "one event for the one link");
    }
}
