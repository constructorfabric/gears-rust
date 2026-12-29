#![allow(clippy::unwrap_used, reason = "test code")]

use std::time::Duration;

use super::{CacheTime, Clock};

#[tokio::test]
async fn controlled_time_stands_still_between_advances() {
    let time = CacheTime::new();
    let clock = Clock::controlled(&time);
    let before = clock.now();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let after = clock.now();
    assert!(
        after.monotonic == before.monotonic && after.wall == before.wall,
        "no time passes without an advance"
    );
}

#[test]
fn an_advance_moves_both_clocks_together() {
    let time = CacheTime::new();
    let clock = Clock::controlled(&time);
    let before = clock.now();
    time.advance(Duration::from_secs(90));
    let after = clock.now();
    assert_eq!(after.monotonic - before.monotonic, Duration::from_secs(90));
    assert_eq!(after.wall - before.wall, time::Duration::seconds(90));
}

#[test]
fn an_advance_saturates_and_never_goes_back() {
    let time = CacheTime::new();
    let clock = Clock::controlled(&time);
    let start = clock.now();
    time.advance(CacheTime::LIMIT.saturating_sub(Duration::from_secs(1)));
    time.advance(Duration::MAX);
    let capped = clock.now();
    time.advance(Duration::from_secs(1));
    let after = clock.now();
    assert_eq!(capped.monotonic - start.monotonic, CacheTime::LIMIT);
    assert!(
        after.monotonic == capped.monotonic && after.wall == capped.wall,
        "time stays at the limit"
    );
}
