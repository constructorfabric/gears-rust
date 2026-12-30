use task_engine_sdk::wait::{WaitCondition, WaitGroup, WaitSpec, WaitTimeout};
use task_engine_sdk::{Reason, TaskEngineError, WaitMode, WaitTimeoutAction};
use time::{Duration, OffsetDateTime};

use super::*;

fn at(secs: i64) -> OffsetDateTime {
    OffsetDateTime::UNIX_EPOCH + Duration::seconds(secs)
}

fn timer(secs: i64) -> WaitCondition {
    WaitCondition {
        key: None,
        spec: WaitSpec::Timer {
            resume_at: at(secs),
        },
    }
}

#[test]
fn a_group_of_timers_is_accepted() {
    let group = WaitGroup {
        mode: WaitMode::Any,
        conditions: vec![timer(30), timer(10)],
        timeout: Some(WaitTimeout {
            at: at(20),
            action: WaitTimeoutAction::Resume,
        }),
    };
    let park = Park::check(&group, 16).expect("accepted");
    assert_eq!(park.resume_at, vec![at(30), at(10)]);
    assert_eq!(park.first_due(), Some(at(10)));
    assert_eq!(park.timeout, Some((at(20), WaitTimeoutAction::Resume)));
}

#[test]
fn an_empty_or_too_large_group_is_refused() {
    let mut group = WaitGroup::timer(at(10));
    group.conditions.clear();
    assert!(Park::check(&group, 16).is_err());
    group.conditions = vec![timer(1), timer(2), timer(3)];
    assert!(Park::check(&group, 2).is_err());
    assert!(Park::check(&group, 3).is_ok());
}

#[test]
fn a_kind_of_a_later_phase_is_refused_by_name() {
    let mut group = WaitGroup::timer(at(10));
    group.conditions.push(WaitCondition {
        key: None,
        spec: WaitSpec::Children,
    });
    let error = TaskEngineError::from(Park::check(&group, 16).expect_err("refused"));
    assert_eq!(error.status_code(), 400);
    assert_eq!(Reason::of(&error), Some(Reason::FeatureNotAvailable));
    assert!(format!("{error:?}").contains("children"));
}

#[test]
fn all_waits_for_every_condition_and_any_for_the_first() {
    let facts = |mode, satisfied, pending| GroupFacts {
        mode,
        satisfied,
        pending,
        timeout: None,
    };
    assert_eq!(
        verdict(&facts(WaitMode::All, 1, 1), at(0)),
        Verdict::Pending
    );
    assert_eq!(verdict(&facts(WaitMode::All, 2, 0), at(0)), Verdict::Met);
    assert_eq!(
        verdict(&facts(WaitMode::Any, 0, 2), at(0)),
        Verdict::Pending
    );
    assert_eq!(verdict(&facts(WaitMode::Any, 1, 1), at(0)), Verdict::Met);
}

#[test]
fn a_group_that_is_not_met_in_time_times_out() {
    let facts = GroupFacts {
        mode: WaitMode::All,
        satisfied: 1,
        pending: 1,
        timeout: Some((at(50), WaitTimeoutAction::Fail)),
    };
    assert_eq!(verdict(&facts, at(49)), Verdict::Pending);
    assert_eq!(
        verdict(&facts, at(50)),
        Verdict::TimedOut(WaitTimeoutAction::Fail)
    );
    // Met at the same moment: the task goes on.
    let met = GroupFacts {
        satisfied: 2,
        pending: 0,
        ..facts
    };
    assert_eq!(verdict(&met, at(50)), Verdict::Met);
}

#[test]
fn the_next_look_is_at_the_earliest_open_time() {
    assert_eq!(next_due(&[at(30), at(10)], Some(at(20))), Some(at(10)));
    assert_eq!(next_due(&[at(30)], Some(at(20))), Some(at(20)));
    assert_eq!(next_due(&[], None), None);
}

fn named(key: &str, secs: i64) -> WaitCondition {
    WaitCondition {
        key: Some(key.to_owned()),
        ..timer(secs)
    }
}

#[test]
fn the_name_of_a_condition_is_kept_with_its_time() {
    let group = WaitGroup {
        mode: WaitMode::Any,
        conditions: vec![named("reminder", 30), timer(20), named("deadline", 10)],
        timeout: None,
    };
    let park = Park::check(&group, 16).expect("accepted");
    assert_eq!(park.resume_at, vec![at(30), at(20), at(10)]);
    assert_eq!(
        park.keys,
        vec![
            Some("reminder".to_owned()),
            None,
            Some("deadline".to_owned())
        ]
    );
}

#[test]
fn a_name_that_cannot_be_stored_is_refused() {
    let with = |key: String| WaitGroup {
        mode: WaitMode::All,
        conditions: vec![named(&key, 10)],
        timeout: None,
    };
    assert!(Park::check(&with("k".repeat(KEY_MAX_CHARS)), 16).is_ok());
    // Counted in characters, as the column is.
    assert!(Park::check(&with("\u{fc}".repeat(KEY_MAX_CHARS)), 16).is_ok());
    let with_nul = "a\u{0}b".to_owned();
    for refused in [String::new(), "k".repeat(KEY_MAX_CHARS + 1), with_nul] {
        let error = Park::check(&with(refused), 16).expect_err("refused");
        assert_eq!(TaskEngineError::from(error).status_code(), 400);
    }
}
