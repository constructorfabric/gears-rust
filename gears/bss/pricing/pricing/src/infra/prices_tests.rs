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

/// A combination whose ends are those of one already tried, in any order, is not tried again, so it
/// does not use up a try. The last two stops end the same two prices: of the first eight combinations
/// two give ends that came before, and the eighth way out is the tenth combination.
#[test]
fn a_way_out_with_the_same_ends_is_tried_once() {
    let choices = [
        vec![end(1, 7), end(2, 7)],
        vec![end(3, 6), end(4, 6)],
        vec![end(5, 5), end(6, 5)],
        vec![end(5, 5), end(6, 5)],
    ];
    let old: Vec<Ends> = combinations(&choices).take(WAYS_OUT).collect();
    let (tried, more) = ways(&choices);
    let set = |ends: &Ends| ends.iter().copied().collect::<BTreeSet<_>>();
    let distinct: BTreeSet<_> = old.iter().map(set).collect();
    assert_eq!(distinct.len(), 6, "two of the first eight repeat others");
    assert_eq!(tried.len(), WAYS_OUT);
    let once: BTreeSet<_> = tried.iter().map(set).collect();
    assert_eq!(once.len(), WAYS_OUT, "{tried:?}");
    assert_eq!(tried[6], [end(2, 7), end(3, 6), end(5, 5)]);
    assert_eq!(tried[7], [end(2, 7), end(3, 6), end(5, 5), end(6, 5)]);
    assert!(more, "four more ways out are left");
}

/// The search stops at [`WAYS_OUT`] different ways out, and says whether any is left: three stops with
/// two candidates each give exactly eight, four give sixteen. Stops that share the prices of their
/// candidates give few different ends in many combinations: only the first [`COMBINATIONS_READ`] are
/// read, so an end of the second price alone, the last of 2^40, is never tried.
#[test]
fn the_ways_out_stop_at_the_limit() {
    let stops = |count: u128| -> Vec<Ends> {
        (0..count)
            .map(|stop| vec![end(2 * stop, 5), end(2 * stop + 1, 5)])
            .collect()
    };
    assert_eq!(ways(&stops(3)), (combinations(&stops(3)).collect(), false));
    let (tried, more) = ways(&stops(4));
    assert_eq!(
        tried,
        combinations(&stops(4)).take(WAYS_OUT).collect::<Vec<_>>()
    );
    assert!(more);
    let shared: Vec<Ends> = (0..40).map(|_| vec![end(1, 5), end(2, 5)]).collect();
    let (tried, more) = ways(&shared);
    assert_eq!(tried, [vec![end(1, 5)], vec![end(1, 5), end(2, 5)]]);
    assert!(more, "most of the 2^40 combinations are not read");
}

/// The detail says that the search stopped looking when the limit cut it, after why the first way out
/// that was tried is none.
#[test]
fn the_detail_says_when_the_search_stopped() {
    let why = "new sales would pay price 00000000-0000-0000-0000-000000000009 from 2031-03-05";
    let ends = [end(1, 5), end(2, 5)];
    let first = format!(
        "with an end of price {} on 2031-03-05 and an end of price {} on 2031-03-05, {why}",
        Uuid::from_u128(1),
        Uuid::from_u128(2)
    );
    assert_eq!(tried_words(&ends, why, None), first);
    assert_eq!(
        tried_words(&ends, why, Some(WAYS_OUT)),
        format!("{first}; only the first 8 ways out were tried")
    );
}
