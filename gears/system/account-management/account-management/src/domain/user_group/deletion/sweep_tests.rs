#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use time::OffsetDateTime;
use tokio::time::Instant;
use toolkit_macros::domain_model;

use super::UserGroupDeletionSweep;
use crate::domain::error::{DomainError, UnfinishedChange};
use crate::domain::ports::metrics::UserGroupDeletionMetricsPort;
use crate::domain::ports::metrics::UserGroupDeletionSweepOutcome::{
    self, Blocked, Broken, Deleted, Superseded, Undecided,
};
use crate::domain::tenant::test_support::{FakeTenantRepo, mock_enforcer};
use crate::domain::user_group::deletion::model::{Attempt, DeletionOutcome, GroupDeletionBacklog};
use crate::domain::user_group::deletion::service::UserGroupDeletionService;
use crate::domain::user_group::deletion::test_support::{Step, Surroundings, Verdict};
use crate::domain::user_group::grants::StoredGrantMode;

/// The time limit of a pass.
const PASS: Duration = Duration::from_secs(60);

#[domain_model]
#[derive(Default)]
struct Metrics {
    swept: Mutex<HashMap<UserGroupDeletionSweepOutcome, u64>>,
    unfinished: Mutex<Option<u64>>,
    oldest: Mutex<Option<Duration>>,
}

impl UserGroupDeletionMetricsPort for Metrics {
    fn user_group_deletions(&self, unfinished: u64) {
        *self.unfinished.lock().unwrap() = Some(unfinished);
    }

    fn user_group_deletion_oldest_unfinished(&self, age: Duration) {
        *self.oldest.lock().unwrap() = Some(age);
    }

    fn user_group_deletion_sweep(&self, outcome: UserGroupDeletionSweepOutcome) {
        *self.swept.lock().unwrap().entry(outcome).or_default() += 1;
    }
}

#[domain_model]
struct Fixture {
    sweep: UserGroupDeletionSweep,
    asked: Arc<Surroundings>,
    metrics: Arc<Metrics>,
}

fn fixture() -> Fixture {
    let asked = Arc::new(Surroundings::default());
    let metrics = Arc::new(Metrics::default());
    let service = UserGroupDeletionService::new(
        Arc::new(FakeTenantRepo::new()),
        Arc::clone(&asked) as _,
        Arc::clone(&asked) as _,
        mock_enforcer(),
    );
    let sweep = UserGroupDeletionSweep::new(
        Arc::new(service),
        Arc::clone(&asked) as _,
        Arc::clone(&metrics) as _,
    );
    Fixture {
        sweep,
        asked,
        metrics,
    }
}

impl Fixture {
    async fn pass(&self) {
        self.sweep.run(Instant::now() + PASS).await;
    }

    fn swept(&self) -> HashMap<UserGroupDeletionSweepOutcome, u64> {
        std::mem::take(&mut *self.metrics.swept.lock().unwrap())
    }
}

#[tokio::test]
async fn every_deletion_gets_its_verdict_and_what_fails_comes_last() {
    let f = fixture();
    let [free, unknown, blocked, broken] = [(); 4].map(|()| f.asked.store().group_id);
    let failure = DomainError::service_unavailable("no database");
    f.asked.say([
        Verdict::Free,
        Verdict::NoAnswer,
        Verdict::Blocked,
        Verdict::Free,
    ]);
    let ended = |outcome| Attempt::Ended {
        outcome,
        by_this_attempt: true,
    };
    f.asked.ends.lock().unwrap().extend([
        Ok(ended(DeletionOutcome::Deleted)),
        Ok(ended(DeletionOutcome::Blocked)),
        Err(failure),
    ]);

    f.pass().await;

    let expected = [
        Step::AskAuthority(free),
        Step::End(free, false, false),
        Step::AskAuthority(unknown),
        Step::Postpone(unknown),
        Step::AskAuthority(blocked),
        Step::End(blocked, true, false),
        Step::AskAuthority(broken),
        Step::End(broken, false, false),
        Step::Postpone(broken),
    ];
    assert_eq!(f.asked.take_steps(), expected);
    let expected = HashMap::from([(Deleted, 1), (Blocked, 1), (Undecided, 2)]);
    assert_eq!(f.swept(), expected);

    // Never give up: what is unfinished is there again.
    f.pass().await;
    assert_eq!(f.swept(), HashMap::from([(Deleted, 4)]));
}

#[tokio::test]
async fn a_panic_concerns_one_deletion_only() {
    let f = fixture();
    let [broken, free] = [(); 2].map(|()| f.asked.store().group_id);
    f.asked.say([Verdict::Panics]);

    f.pass().await;

    let expected = [
        Step::AskAuthority(broken),
        Step::Postpone(broken),
        Step::AskAuthority(free),
        Step::End(free, false, false),
    ];
    assert_eq!(f.asked.take_steps(), expected);
    assert_eq!(f.swept(), HashMap::from([(Broken, 1), (Deleted, 1)]));
}

/// Somebody holds the write row of a tenant. Each attempt there waits ten seconds,
/// and a pass has 180: the deletions of the other tenants would never get a turn.
#[tokio::test]
async fn a_blocked_tenant_costs_one_attempt_and_goes_behind_the_others() {
    let f = fixture();
    let [first, second, third] = [(); 3].map(|()| f.asked.store().group_id);
    let elsewhere = f.asked.store_elsewhere().group_id;
    let blocked = DomainError::ServiceUnavailable {
        detail: "too many changes".to_owned(),
        retry_after: None,
        cause: Some(Box::new(UnfinishedChange::TenantBusy)),
    };
    f.asked.ends.lock().unwrap().push_back(Err(blocked));

    f.pass().await;

    let expected = [
        Step::AskAuthority(first),
        Step::End(first, false, false),
        Step::Postpone(first),
        Step::Postpone(second),
        Step::Postpone(third),
        Step::AskAuthority(elsewhere),
        Step::End(elsewhere, false, false),
    ];
    assert_eq!(f.asked.take_steps(), expected);
    assert_eq!(f.swept(), HashMap::from([(Undecided, 1), (Deleted, 1)]));

    f.pass().await;
    assert_eq!(f.swept(), HashMap::from([(Deleted, 3)]), "the next pass");
}

/// It looks like a grant authority that is down as long as nobody counts it
/// apart. It keeps its place at the end, and the others go on.
#[tracing_test::traced_test]
#[tokio::test]
async fn a_deletion_that_can_never_end_is_an_error_with_an_outcome_of_its_own() {
    let f = fixture();
    let [broken, free] = [(); 2].map(|()| f.asked.store().group_id);
    let contradiction = DomainError::internal("the group is not being deleted");
    f.asked.ends.lock().unwrap().push_back(Err(contradiction));

    f.pass().await;

    assert_eq!(f.swept(), HashMap::from([(Broken, 1), (Deleted, 1)]));
    let steps = f.asked.take_steps();
    assert!(steps.contains(&Step::Postpone(broken)), "{steps:?}");
    assert!(steps.contains(&Step::End(free, false, false)), "{steps:?}");
    logs_assert(|lines| {
        let is_error = |line: &&&str| {
            line.contains("ERROR") && line.contains("the group is not being deleted")
        };
        match lines.iter().filter(is_error).count() {
            1 => Ok(()),
            errors => Err(format!("{errors} errors: {lines:?}")),
        }
    });
}

#[tokio::test]
async fn a_deletion_that_somebody_else_ends_is_counted_as_such() {
    let f = fixture();
    f.asked.store();
    f.asked.ends.lock().unwrap().push_back(Ok(Attempt::Ended {
        outcome: DeletionOutcome::Blocked,
        by_this_attempt: false,
    }));

    f.pass().await;

    assert_eq!(f.swept(), HashMap::from([(Superseded, 1)]));
}

/// A process that runs in another mode decides nothing. The operator gets one
/// line for a pass, however many deletions there are.
#[tracing_test::traced_test]
#[tokio::test]
async fn another_grant_mode_ends_the_pass_with_one_line() {
    let f = fixture();
    let first = f.asked.store().group_id;
    f.asked.store();
    let other_mode = Attempt::OtherMode(Some(StoredGrantMode::Disabled));
    f.asked.ends.lock().unwrap().push_back(Ok(other_mode));

    f.pass().await;

    let expected = [Step::AskAuthority(first), Step::End(first, false, false)];
    assert_eq!(f.asked.take_steps(), expected);
    assert_eq!(f.swept(), HashMap::from([(Undecided, 1)]));
    logs_assert(|lines| {
        let both = |line: &&&str| line.contains("process=required stored=disabled");
        match lines.iter().filter(both).count() {
            1 => Ok(()),
            lines => Err(format!("{lines} lines")),
        }
    });
}

/// One group about which the authority never answers must not use up every pass.
#[tokio::test(start_paused = true)]
async fn a_pass_ends_in_time_and_the_deletion_that_used_it_up_comes_last() {
    let f = fixture();
    let first = f.asked.store().group_id;
    f.asked.store();
    f.asked.say([Verdict::Silent]);
    let begin = Instant::now();

    f.pass().await;

    assert_eq!(begin.elapsed(), PASS);
    let expected = [Step::AskAuthority(first), Step::Postpone(first)];
    assert_eq!(f.asked.take_steps(), expected);
    assert_eq!(f.swept(), HashMap::from([(Undecided, 1)]));
}

#[tokio::test]
async fn the_gauges_show_the_number_and_the_age_of_what_is_not_over() {
    let f = fixture();
    let hour = 60 * PASS;
    let in_an_hour = OffsetDateTime::now_utc() + hour;
    for (unfinished, oldest, at_least) in [
        (2, Some(OffsetDateTime::now_utc() - hour), hour),
        (0, None, Duration::ZERO),
        // The clock of the database is ahead.
        (1, Some(in_an_hour), Duration::ZERO),
    ] {
        *f.asked.backlog.lock().unwrap() = GroupDeletionBacklog { unfinished, oldest };

        f.sweep.report().await;

        assert_eq!(*f.metrics.unfinished.lock().unwrap(), Some(unfinished));
        let age = f.metrics.oldest.lock().unwrap().expect("an age");
        assert!((at_least..at_least + PASS).contains(&age), "{age:?}");
    }
}

#[tracing_test::traced_test]
#[tokio::test]
async fn a_store_that_cannot_be_read_changes_no_gauge_and_ends_nothing() {
    let f = fixture();
    f.asked.store();
    *f.asked.down.lock().unwrap() = true;

    f.sweep.report().await;
    f.pass().await;

    assert_eq!(*f.metrics.unfinished.lock().unwrap(), None);
    assert!(f.asked.take_steps().is_empty());
    assert!(f.swept().is_empty());
    assert!(logs_contain("could not be counted"));
    assert!(logs_contain("could not be read"));
}

/// No deletion of any tenant ends any more, and waiting does not help.
#[tracing_test::traced_test]
#[tokio::test]
async fn a_store_that_refuses_to_be_read_is_an_error_and_counts() {
    let f = fixture();
    f.asked.store();
    *f.asked.refuses.lock().unwrap() = true;

    f.pass().await;

    assert_eq!(f.swept(), HashMap::from([(Broken, 1)]));
    logs_assert(|lines| {
        let is_error = |line: &&&str| line.contains("ERROR") && line.contains("no right to read");
        match lines.iter().filter(is_error).count() {
            1 => Ok(()),
            errors => Err(format!("{errors} errors: {lines:?}")),
        }
    });
}
