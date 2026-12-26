//! The report of links whose user is gone: the scenarios that run on `SQLite`
//! and on Postgres.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use account_management::domain::ports::metrics::OrphanCheckOutcome::{self, Absent, Present};
use account_management::domain::ports::metrics::{NoopMetrics, OrphanMetricsPort};
use account_management::domain::user::pending_deprovision::PendingDeprovisionRepo;
use account_management::domain::user::point_read::UserPointRead;
use account_management::domain::user_group::orphans::{LinkedUserRepo, OrphanReport};
use account_management::infra::storage::repo_impl::LinkedUserRepoImpl;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::membership::{Members, assert_fresh};
use super::{Harness, types_registry_for_users};

/// What a report has counted.
#[derive(Default)]
pub struct Counted(Mutex<HashMap<OrphanCheckOutcome, u64>>);

impl OrphanMetricsPort for Counted {
    fn user_group_orphan_check(&self, outcome: OrphanCheckOutcome, number: u64) {
        *self.0.lock().unwrap().entry(outcome).or_default() += number;
    }
}

impl Counted {
    #[track_caller]
    pub fn assert(&self, expected: &[(OrphanCheckOutcome, u64)]) {
        let counted = std::mem::take(&mut *self.0.lock().unwrap());
        assert_eq!(counted, expected.iter().copied().collect());
    }
}

impl Members {
    pub fn linked_users(&self) -> LinkedUserRepoImpl {
        LinkedUserRepoImpl::new(Arc::clone(&self.harness.provider))
    }

    pub fn orphan_report(&self, metrics: Arc<dyn OrphanMetricsPort>, batch: u32) -> OrphanReport {
        let point_read = UserPointRead::new(
            Arc::clone(&self.harness.repo) as _,
            Arc::clone(&self.idp) as _,
            types_registry_for_users(),
        );
        OrphanReport::new(
            Arc::new(self.linked_users()),
            Arc::new(self.deletions()),
            point_read,
            types_registry_for_users(),
            metrics,
            batch,
        )
    }

    /// Without a question to the provider, for tests about the deletions.
    pub fn no_orphan_report(&self) -> OrphanReport {
        self.orphan_report(Arc::new(NoopMetrics), 0)
    }

    /// The users that the report reads from here on, with their tenants.
    async fn linked_from(&self, start: Uuid, limit: u64) -> Vec<(Uuid, Uuid)> {
        let users = self.linked_users().linked_users(start, limit).await;
        let users = users.expect("read the links").into_iter();
        users.map(|user| (user.user_id, user.tenant_id)).collect()
    }
}

/// One test per scenario. `$setup` is a function that returns the harness of a
/// new database and whatever must live as long as the database.
macro_rules! orphan_scenarios {
    ($setup:path) => {
        orphan_scenarios! { $setup =>
            linked_users_come_once_in_a_walk_around_their_ids
            users_whose_deletion_is_recorded_are_left_out
            a_pass_reports_missing_users_and_removes_nothing
        }
    };
    ($setup:path => $($scenario:ident)+) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn $scenario() {
                let (harness, _database) = $setup().await;
                crate::common::orphans::$scenario(harness).await;
            }
        )+
    };
}

pub async fn linked_users_come_once_in_a_walk_around_their_ids(harness: Harness) {
    let m = Members::new(harness).await;
    assert!(m.linked_from(Uuid::nil(), 10).await.is_empty());
    let id = |n: u128| Uuid::from_u128(n << 100);
    let groups = [m.group().await, m.group().await];
    let of_the_child = m.group_in(m.child).await;
    for user in [id(1), id(2), id(3), id(4)] {
        for group in groups {
            m.link(m.tenant, group, user).await;
        }
    }
    // The same id in two tenants is two users.
    m.link(m.child, of_the_child, id(2)).await;
    let two = super::sorted(vec![m.tenant, m.child]).into_iter();
    let two: Vec<_> = two.map(|tenant| (id(2), tenant)).collect();
    let [one, three, four] = [id(1), id(3), id(4)].map(|user| (user, m.tenant));

    let everybody = [vec![one], two.clone(), vec![three, four]].concat();
    let from_three = [vec![three, four, one], two].concat();
    let after_two = Uuid::from_u128(id(2).as_u128() + 1);
    for (start, all) in [
        (Uuid::nil(), &everybody),
        (Uuid::max(), &everybody),
        // Around the end, up to the start and not further.
        (id(3), &from_three),
        (after_two, &from_three),
    ] {
        for limit in [2, 3, 100] {
            let expected = &all[..all.len().min(limit)];
            let linked = m.linked_from(start, limit as u64).await;
            assert_eq!(linked, expected, "{limit} from {start}");
        }
    }
}

/// The sweep of the user deletions looks after them, whatever their phase is.
pub async fn users_whose_deletion_is_recorded_are_left_out(harness: Harness) {
    let m = Members::new(harness).await;
    let group = m.group().await;
    let [pending, confirmed, completed, other] = [m.user(), m.user(), m.user(), m.user()];
    for user in [pending, confirmed, completed] {
        m.start_user_deletion(user).await;
    }
    let deletions = m.deletions();
    for user in [confirmed, completed] {
        let done = deletions
            .confirmed(m.tenant, user, None, Box::new(|| {}))
            .await;
        done.expect("confirmed");
    }
    let done = deletions
        .completed(m.tenant, completed, Box::new(|| {}))
        .await;
    done.expect("completed");
    // The deletions of another tenant say nothing about this one.
    let elsewhere = deletions.begin(m.child, other, Uuid::new_v4()).await;
    elsewhere.expect("begin");
    for user in [pending, confirmed, completed, other] {
        m.link(m.tenant, group, user).await;
    }

    let linked = m.linked_from(Uuid::nil(), 100).await;

    assert_eq!(linked, [(other, m.tenant)]);
}

pub async fn a_pass_reports_missing_users_and_removes_nothing(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, other) = (m.group().await, m.group().await);
    let (present, gone) = (m.user(), m.user());
    for (group, user) in [(group, present), (group, gone), (other, gone)] {
        assert_fresh(m.add(group, user).await);
    }
    m.idp.delete(m.tenant, gone);
    let before = m.idp.reads();
    let counted = Arc::new(Counted::default());
    let report = m.orphan_report(Arc::clone(&counted) as _, 20);

    m.sweep_with(report, &CancellationToken::new()).await;

    counted.assert(&[(Present, 1), (Absent, 1)]);
    assert_eq!(m.idp.reads() - before, 2, "one read for each user");
    assert_eq!(m.of(group).await, super::sorted(vec![present, gone]));
    assert_eq!(m.of(other).await, [gone]);
    assert_eq!(m.deletion(gone).await, None);
    let removed = m.events().await;
    let mut removed = removed.iter().filter(|event| event.0 == "member_removed");
    assert_eq!(removed.next(), None);
}
