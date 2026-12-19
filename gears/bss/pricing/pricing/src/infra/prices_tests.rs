//! The ways out of `PAIR_RETURN_STOPPED` that a refusal tries (D-566).
#![allow(clippy::expect_used, clippy::unwrap_used)]
use super::*;

fn end(price: u128, day: u8) -> (Uuid, Date) {
    let on = Date::from_calendar_date(2031, time::Month::March, day).unwrap();
    (Uuid::from_u128(price), on)
}

/// One end per stop, the last stop's candidates first, and two stops on one price take its earlier
/// end.
#[test]
fn the_ways_out_take_one_end_per_stop_in_order() {
    let choices = [vec![end(1, 5), end(2, 5)], vec![end(3, 7), end(1, 3)]];
    let all: Vec<Ends> = combinations(&choices).collect();
    assert_eq!(
        all,
        [
            vec![end(1, 5), end(3, 7)],
            vec![end(1, 3)],
            vec![end(2, 5), end(3, 7)],
            vec![end(2, 5), end(1, 3)],
        ]
    );
}

/// A unit that lifts many stops builds only the ends it tries: all of 2^100 would never come back.
#[test]
fn the_ways_out_are_built_as_they_are_tried() {
    let choices: Vec<Ends> = (0..100)
        .map(|stop| vec![end(2 * stop, 5), end(2 * stop + 1, 5)])
        .collect();
    let tried: Vec<Ends> = combinations(&choices).take(8).collect();
    assert_eq!(tried.len(), 8);
    assert!(tried.iter().all(|ends| ends.len() == 100));
    assert_eq!(tried[7][97..], [end(195, 5), end(197, 5), end(199, 5)]);
}
