use super::*;
use crate::domain::slots::created_at_millis;

#[test]
fn identifiers_are_valid_v7_and_strictly_increasing() {
    let before = now_millis();
    let ids: Vec<Uuid> = (0..10_000).map(|_| next_v7()).collect();
    for id in &ids {
        assert_eq!(id.get_version_num(), 7);
        assert_eq!(id.get_variant(), uuid::Variant::RFC4122);
    }
    assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(
        ids.windows(2)
            .all(|pair| position_of(pair[0]) < position_of(pair[1]))
    );
    // The time inside the identifier is the clock, or slightly ahead of it
    // after a burst.
    let first = created_at_millis(ids[0]).expect("a v7 identifier");
    assert!(
        first >= before && first <= before + 1_000,
        "{first} vs {before}"
    );
}

#[test]
fn a_clock_that_goes_back_does_not_repeat_positions() {
    // Its own counter, so the identifiers of other tests keep the real time.
    let last = AtomicU64::new(0);
    let ahead = next_position(&last, now_millis() + 60_000);
    let behind = next_position(&last, now_millis());
    assert_eq!(behind, ahead + 1);
    let later = next_position(&last, now_millis() + 120_000);
    assert!(
        later > behind + 1,
        "the clock is followed again once it is ahead"
    );
}

#[test]
fn identifiers_from_many_threads_are_unique() {
    let handles: Vec<_> = (0..8)
        .map(|_| std::thread::spawn(|| (0..2_000).map(|_| next_v7()).collect::<Vec<_>>()))
        .collect();
    let mut all = std::collections::HashSet::new();
    for handle in handles {
        for id in handle.join().expect("the thread finished") {
            assert!(
                all.insert(position_of(id)),
                "a position was handed out twice"
            );
        }
    }
    assert_eq!(all.len(), 16_000);
}
