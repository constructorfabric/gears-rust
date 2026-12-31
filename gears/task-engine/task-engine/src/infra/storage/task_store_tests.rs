//! Tests of the task store that need no database.

use uuid::Uuid;

use super::{REPORTED_MOST, first_report_of};

#[test]
fn the_unreadable_settings_of_a_task_are_reported_once() {
    let task = Uuid::new_v4();
    assert!(first_report_of(task));
    assert!(!first_report_of(task));
    assert!(!first_report_of(task));
    assert!(first_report_of(Uuid::new_v4()), "another task is its own");

    // The memory is bounded: after many other tasks the first one is
    // reported once more, and then not again.
    for _ in 0..=REPORTED_MOST {
        first_report_of(Uuid::new_v4());
    }
    assert!(first_report_of(task));
    assert!(!first_report_of(task));
}
