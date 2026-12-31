use time::macros::datetime;

use super::*;

fn noon() -> OffsetDateTime {
    datetime!(2026-03-01 12:00:00 UTC)
}

fn secs(secs: i64) -> Duration {
    Duration::seconds(secs)
}

#[test]
fn each_setback_in_a_row_makes_the_pause_longer_up_to_a_limit() {
    let setbacks = Setbacks::default();
    let task = Uuid::new_v4();
    let pauses: Vec<i64> = (0..7)
        .map(|_| setbacks.note(task, Cause::CutOff, noon()).0.whole_seconds())
        .collect();
    assert_eq!(pauses, vec![60, 120, 240, 480, 960, 960, 960]);

    // A step that fails is tried again sooner, and never later than an
    // instance keeps a timer anyway.
    let other = Uuid::new_v4();
    let pauses: Vec<i64> = (0..6)
        .map(|_| setbacks.note(other, Cause::Error, noon()).0.whole_seconds())
        .collect();
    assert_eq!(pauses, vec![5, 10, 20, 40, 60, 60]);

    // A task that changed is read again by the next round; only one
    // that changes under every try is slowed down.
    let third = Uuid::new_v4();
    let pauses: Vec<i128> = (0..4)
        .map(|_| {
            setbacks
                .note(third, Cause::Race, noon())
                .0
                .whole_milliseconds()
        })
        .collect();
    assert_eq!(pauses, vec![0, 500, 1_000, 2_000]);
    assert_eq!(setbacks.note(third, Cause::Race, noon()).1, 5);
}

#[test]
fn a_task_waits_for_its_pause_and_no_longer() {
    let setbacks = Setbacks::default();
    let (task, other) = (Uuid::new_v4(), Uuid::new_v4());
    assert_eq!(setbacks.wait(task, noon()), None);

    assert_eq!(setbacks.note(task, Cause::CutOff, noon()), (secs(60), 1));
    assert_eq!(setbacks.wait(task, noon() + secs(20)), Some(secs(40)));
    assert_eq!(setbacks.wait(task, noon() + secs(60)), None);
    // Another task does not wait for it.
    assert_eq!(setbacks.wait(other, noon() + secs(20)), None);
}

#[test]
fn a_success_clears_the_setbacks_of_a_task() {
    let setbacks = Setbacks::default();
    let task = Uuid::new_v4();
    setbacks.note(task, Cause::CutOff, noon());
    setbacks.note(task, Cause::CutOff, noon());
    setbacks.clear(task);
    assert_eq!(setbacks.wait(task, noon()), None);
    // And the next setback counts as the first.
    assert_eq!(setbacks.note(task, Cause::CutOff, noon()), (secs(60), 1));
}

#[test]
fn many_tasks_that_were_cut_off_hold_every_other_task_back() {
    let setbacks = Setbacks::default();
    let other = Uuid::new_v4();
    for index in 0..CUT_OFF_TASKS_MAX {
        assert_eq!(setbacks.wait(other, noon()), None, "after {index}");
        let at = noon() + secs(i64::try_from(index).expect("small"));
        setbacks.note(Uuid::new_v4(), Cause::CutOff, at);
    }
    // Each of them may hold a connection. Nothing else is started until
    // the first of them may be tried again.
    assert_eq!(setbacks.wait(other, noon() + secs(10)), Some(secs(50)));
    assert_eq!(setbacks.wait(other, noon() + secs(61)), None);

    // Tasks that failed for another reason hold nobody back.
    let setbacks = Setbacks::default();
    for _ in 0..(CUT_OFF_TASKS_MAX * 2) {
        setbacks.note(Uuid::new_v4(), Cause::Error, noon());
    }
    assert_eq!(setbacks.wait(other, noon()), None);
}

#[test]
fn old_entries_are_dropped_when_too_many_tasks_are_remembered() {
    let setbacks = Setbacks::default();
    for _ in 0..TRACKED_MAX {
        setbacks.note(Uuid::new_v4(), Cause::Race, noon());
    }
    // Full, and nothing is old yet: a new task is not remembered.
    let task = Uuid::new_v4();
    assert_eq!(setbacks.note(task, Cause::Error, noon()), (secs(5), 1));
    assert_eq!(setbacks.wait(task, noon()), None);

    // Later the old entries go, and there is room again.
    let later = noon() + STALE_AFTER + secs(1);
    assert_eq!(setbacks.note(task, Cause::Error, later), (secs(5), 1));
    assert_eq!(setbacks.wait(task, later), Some(secs(5)));
}
