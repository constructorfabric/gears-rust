use std::time::Duration;

use time::OffsetDateTime;

use super::waiting_since;

#[test]
fn the_oldest_work_waits_since_it_began() {
    let now = OffsetDateTime::now_utc();

    let age = waiting_since(Some(now - Duration::from_mins(5)));

    assert!(
        age >= Duration::from_mins(5) && age < Duration::from_mins(6),
        "{age:?}"
    );
    assert_eq!(waiting_since(None), Duration::ZERO, "nothing waits");
    let ahead = waiting_since(Some(now + Duration::from_mins(5)));
    assert_eq!(ahead, Duration::ZERO, "the clock of the database is ahead");
}
