use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::*;

fn start() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_800_000_000).expect("a time")
}

fn minutes(count: i64) -> OffsetDateTime {
    start() + Duration::minutes(count)
}

const MINUTE_MS: i64 = 60_000;

fn hold(
    held_at: Option<OffsetDateTime>,
    until: Option<OffsetDateTime>,
    held_total_ms: i64,
) -> queue_hold::Model {
    queue_hold::Model {
        queue_id: Uuid::nil(),
        reason: None,
        held_by: None,
        held_by_tenant_id: None,
        held_at,
        until,
        held_total_ms,
    }
}

/// A queue timeout that was set at the start.
fn set_at_start(held_base_ms: Option<i64>) -> timer::Model {
    timer::Model {
        id: Uuid::nil(),
        task_id: Uuid::nil(),
        owner_tenant_id: Uuid::nil(),
        timer_type_code: TimerKind::Queue.code(),
        bg_slot: 0,
        fires_at: minutes(60),
        expected_state_code: None,
        status_code: TIMER_PENDING,
        claimed_by: None,
        claim_until: None,
        held_base_ms,
        cascade_kind: None,
        cascade_generation: None,
        cascade_after_task_id: None,
        created_at: start(),
    }
}

const HOUR_SECS: u32 = 3_600;

#[test]
fn a_queue_that_was_never_held_has_no_held_time() {
    let held = held_time(None, minutes(30));
    assert_eq!(
        held,
        HeldTime {
            ms: 0,
            held_now: false
        }
    );
}

#[test]
fn the_held_time_is_the_ended_holds_plus_the_one_in_force() {
    // Released: only the total counts.
    let released = hold(None, None, 7 * MINUTE_MS);
    assert_eq!(
        held_time(Some(&released), minutes(30)),
        HeldTime {
            ms: 7 * MINUTE_MS,
            held_now: false
        }
    );
    // In force since minute 10, with 7 minutes of earlier holds.
    let in_force = hold(Some(minutes(10)), None, 7 * MINUTE_MS);
    assert_eq!(
        held_time(Some(&in_force), minutes(30)),
        HeldTime {
            ms: 27 * MINUTE_MS,
            held_now: true
        }
    );
    // A hold that ends by itself counts up to its end, and no further.
    let timed = hold(Some(minutes(10)), Some(minutes(20)), 0);
    assert_eq!(
        held_time(Some(&timed), minutes(15)),
        HeldTime {
            ms: 5 * MINUTE_MS,
            held_now: true
        }
    );
    assert_eq!(
        held_time(Some(&timed), minutes(30)),
        HeldTime {
            ms: 10 * MINUTE_MS,
            held_now: false
        }
    );
}

#[test]
fn time_on_hold_is_added_to_the_time_a_task_may_wait() {
    // The timeout is one hour. The queue was held from minute 5 to
    // minute 55, and the timer fires at minute 60.
    let armed = set_at_start(Some(0));
    let after_hold = HeldTime {
        ms: 50 * MINUTE_MS,
        held_now: false,
    };
    // The task could be claimed for 10 minutes only: 50 more are left.
    assert_eq!(
        queue_recheck(&armed, HOUR_SECS, after_hold, minutes(60)),
        Some(minutes(110))
    );
    assert_eq!(
        queue_recheck(&armed, HOUR_SECS, after_hold, minutes(109)),
        Some(minutes(110))
    );
    // Then its time is over.
    assert_eq!(
        queue_recheck(&armed, HOUR_SECS, after_hold, minutes(110)),
        None
    );
}

#[test]
fn a_task_in_a_queue_that_was_not_held_times_out_when_the_timer_fires() {
    let armed = set_at_start(Some(0));
    let never = HeldTime {
        ms: 0,
        held_now: false,
    };
    assert_eq!(queue_recheck(&armed, HOUR_SECS, never, minutes(60)), None);
}

#[test]
fn time_the_queue_was_held_before_the_task_came_is_not_counted() {
    // Three hours of holds, all of them before the timer was set.
    let armed = set_at_start(Some(180 * MINUTE_MS));
    let same = HeldTime {
        ms: 180 * MINUTE_MS,
        held_now: false,
    };
    assert_eq!(queue_recheck(&armed, HOUR_SECS, same, minutes(60)), None);
}

#[test]
fn a_timer_that_fires_while_the_queue_is_held_only_looks_again() {
    let armed = set_at_start(Some(0));
    let held = HeldTime {
        ms: 55 * MINUTE_MS,
        held_now: true,
    };
    assert_eq!(
        queue_recheck(&armed, HOUR_SECS, held, minutes(60)),
        Some(minutes(120))
    );
}

#[test]
fn a_timer_without_a_noted_held_time_gets_no_extra_time() {
    // A row written before the held time was noted.
    let armed = set_at_start(None);
    let after_hold = HeldTime {
        ms: 50 * MINUTE_MS,
        held_now: false,
    };
    assert_eq!(
        queue_recheck(&armed, HOUR_SECS, after_hold, minutes(60)),
        None
    );
}
