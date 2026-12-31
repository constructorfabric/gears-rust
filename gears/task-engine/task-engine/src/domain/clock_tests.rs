use std::time::Duration as StdDuration;

use time::{Duration, OffsetDateTime};

use super::{Clock, MAX_ROUND_TRIP, Reading};

fn noon() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_800_000_000).expect("a moment")
}

#[test]
fn a_new_clock_is_the_clock_of_the_node() {
    let clock = Clock::node();
    assert_eq!(clock.offset(), Duration::ZERO);
    assert_eq!(clock.at(noon()), noon());
    let before = OffsetDateTime::now_utc();
    let now = clock.now();
    assert!(now >= before && now <= OffsetDateTime::now_utc());
}

#[test]
fn two_nodes_with_different_clocks_agree_after_a_reading() {
    // The clock of the first node is 8 s behind the database, the clock
    // of the second 3 s ahead. Both ask at the same real moment.
    let real = noon();
    let behind = Clock::node();
    let ahead = Clock::node();
    assert!(behind.correct(&Reading {
        asked_at: real - Duration::seconds(8),
        round_trip: StdDuration::ZERO,
        database: real,
    }));
    assert!(ahead.correct(&Reading {
        asked_at: real + Duration::seconds(3),
        round_trip: StdDuration::ZERO,
        database: real,
    }));
    assert_eq!(behind.offset(), Duration::seconds(8));
    assert_eq!(ahead.offset(), Duration::seconds(-3));
    // A minute later each node reads its own clock and both say the
    // same time: a lease one of them writes ends for the other when it
    // ends for the first.
    let later = real + Duration::minutes(1);
    assert_eq!(behind.at(later - Duration::seconds(8)), later);
    assert_eq!(ahead.at(later + Duration::seconds(3)), later);
}

#[test]
fn the_database_is_taken_to_answer_in_the_middle_of_the_round_trip() {
    let clock = Clock::node();
    // Asked at noon by the node's clock, answered 100 ms later with
    // "noon and 50 ms": the clocks agree.
    assert!(clock.correct(&Reading {
        asked_at: noon(),
        round_trip: StdDuration::from_millis(100),
        database: noon() + Duration::milliseconds(50),
    }));
    assert_eq!(clock.offset(), Duration::ZERO);
}

#[test]
fn a_slow_reading_is_used_only_when_it_shows_that_the_clock_is_wrong() {
    let clock = Clock::node();
    assert!(clock.correct(&Reading {
        asked_at: noon(),
        round_trip: StdDuration::ZERO,
        database: noon() + Duration::seconds(2),
    }));
    // The answer took a second: it can be half a second off. It differs
    // from what the clock has by less than that, so it says nothing new.
    let slow = Reading {
        asked_at: noon(),
        round_trip: StdDuration::from_secs(1),
        database: noon() + Duration::milliseconds(2_900),
    };
    assert!(!clock.correct(&slow));
    assert_eq!(clock.offset(), Duration::seconds(2));

    // A reading as slow that is 38 s away shows that the clock is
    // wrong, however inexact it is. A database that always answers
    // slowly does not turn the correction off.
    let far = Reading {
        database: noon() + Duration::seconds(40),
        ..slow
    };
    assert!(clock.correct(&far));
    assert_eq!(clock.offset(), Duration::milliseconds(39_500));

    // A quick reading is always used.
    let quick = Reading {
        asked_at: noon(),
        round_trip: MAX_ROUND_TRIP,
        database: noon() + Duration::milliseconds(39_600),
    };
    assert!(clock.correct(&quick));
    assert_eq!(clock.offset(), Duration::milliseconds(39_475));
}

#[test]
fn no_service_reads_the_clock_of_the_node() {
    // A time a service writes or compares is the time of the shared
    // clock. One read of the node's clock would bring the difference
    // between two nodes back for the leases or deadlines it touches.
    let services = [
        ("tasks.rs", include_str!("service/tasks.rs")),
        ("claim.rs", include_str!("service/claim.rs")),
        ("work.rs", include_str!("service/work.rs")),
        ("queues.rs", include_str!("service/queues.rs")),
    ];
    for (file, text) in services {
        assert_eq!(text.matches("now_utc()").count(), 0, "{file}");
    }
    // The background service reads it once: to compare it with the
    // clock of the database.
    let background = include_str!("service/background.rs");
    assert_eq!(background.matches("now_utc()").count(), 1);
    // The presence of the instances compares times between nodes too.
    let leadership = include_str!("../infra/leadership.rs");
    assert_eq!(leadership.matches("now_utc()").count(), 0);
}

fn millis_of(moment: OffsetDateTime) -> u64 {
    u64::try_from(moment.unix_timestamp_nanos().div_euclid(1_000_000)).expect("after 1970")
}

#[test]
fn the_identifiers_of_two_nodes_follow_the_order_of_their_writes() {
    use crate::domain::slots::created_at_millis;

    // The clock of the first node is 3 s ahead of the database, the clock
    // of the second 8 s behind.
    let real = noon();
    let (ahead_by, behind_by) = (Duration::seconds(3), Duration::seconds(8));
    let (ahead, behind) = (Clock::node(), Clock::node());
    assert!(ahead.correct(&Reading {
        asked_at: real + ahead_by,
        round_trip: StdDuration::ZERO,
        database: real,
    }));
    assert!(behind.correct(&Reading {
        asked_at: real - behind_by,
        round_trip: StdDuration::ZERO,
        database: real,
    }));
    // The first node writes an event of a task; 10 ms later the second
    // node writes the next event of the same task.
    let next = real + Duration::milliseconds(10);
    let first = ahead.id_at(real + ahead_by);
    let second = behind.id_at(next - behind_by);
    assert!(
        first < second,
        "the history lists them as they were written"
    );
    assert_eq!(created_at_millis(first), Some(millis_of(real)));
    assert_eq!(created_at_millis(second), Some(millis_of(next)));

    // With the clocks of the nodes the second event would be listed 11 s
    // before the first.
    let (ahead, behind) = (Clock::node(), Clock::node());
    assert!(ahead.id_at(real + ahead_by) > behind.id_at(next - behind_by));
}

#[test]
fn a_clock_that_is_moved_back_makes_no_identifier_out_of_order() {
    let clock = Clock::node();
    let mut last = clock.id_at(noon());
    // Each correction moves the clock a little further back.
    for step in 1..2_000 {
        let id = clock.id_at(noon() - Duration::milliseconds(step));
        assert_eq!(id.get_version_num(), 7);
        assert!(id > last, "step {step}");
        last = id;
    }
}

#[test]
fn the_rows_of_a_history_take_their_identifiers_from_the_shared_clock() {
    // An event, a tracking entry and a task are listed in the order of
    // their identifiers. One identifier with the time of the node would
    // bring the difference between two nodes into that order.
    let stores = [
        (
            "event_log.rs",
            include_str!("../infra/storage/event_log.rs"),
        ),
        ("tracking.rs", include_str!("../infra/storage/tracking.rs")),
    ];
    for (file, text) in stores {
        assert_eq!(text.matches("next_v7").count(), 0, "{file}");
    }
    // The task service makes one identifier with the clock of the node:
    // the session of a registered task, which nothing is ordered by.
    let tasks = include_str!("service/tasks.rs");
    assert_eq!(tasks.matches("ids::next_v7()").count(), 1);
    assert_eq!(tasks.matches("self.clock.next_id()").count(), 1);
}
