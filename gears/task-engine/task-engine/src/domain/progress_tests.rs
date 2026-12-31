use std::time::Duration;

use task_engine_sdk::Progress;
use time::OffsetDateTime;
use uuid::Uuid;

use super::*;

/// A cache that takes a report as a worker call does.
fn put(
    cache: &ProgressCache,
    task_id: Uuid,
    lease_token: Uuid,
    progress: Progress,
    flush_every: Duration,
) -> bool {
    let fence = Fence {
        task_id,
        lease_token,
        subject: Uuid::nil(),
    };
    cache.put(fence, &AccessScope::allow_all(), progress, flush_every)
}

fn report(percent: u8) -> Progress {
    Progress {
        percent,
        milestone: Some("rendering".to_owned()),
        completed: Some(u64::from(percent)),
        total: Some(100),
        stage: None,
        eta: Some(OffsetDateTime::UNIX_EPOCH + time::Duration::hours(1)),
        reported_at: Some(OffsetDateTime::UNIX_EPOCH),
    }
}

#[test]
fn a_report_out_of_range_is_refused() {
    assert!(check(&report(100)).is_ok());
    assert!(check(&report(101)).is_err());
    let mut wrong = report(10);
    wrong.completed = Some(200);
    assert!(check(&wrong).is_err());
    let mut long = report(10);
    long.stage = Some("x".repeat(LABEL_MAX_CHARS + 1));
    assert!(check(&long).is_err());
}

#[test]
fn a_report_survives_storage() {
    let stored = to_json(&report(40));
    assert_eq!(from_json(&stored), Some(report(40)));
    assert_eq!(from_json(&serde_json::json!({"stage": "x"})), None);
}

#[test]
fn reports_are_written_at_most_once_per_interval() {
    let cache = ProgressCache::default();
    let (task, lease) = (Uuid::new_v4(), Uuid::new_v4());
    let long = Duration::from_hours(1);
    // The first report of a lease is written at once.
    assert!(put(&cache, task, lease, report(1), long));
    cache.written(task, lease, &report(1));
    // The next ones wait for the interval, but readers see them.
    assert!(!put(&cache, task, lease, report(2), long));
    assert_eq!(cache.latest(task, Some(lease)), Some(report(2)));
    assert_eq!(cache.unwritten(task, lease), Some(report(2)));
    // With no interval, and at the end, a report is written at once.
    assert!(put(&cache, task, lease, report(3), Duration::ZERO));
    assert!(put(&cache, task, lease, report(100), long));
    cache.written(task, lease, &report(100));
    assert_eq!(cache.unwritten(task, lease), None);
}

#[test]
fn a_report_of_an_older_lease_is_not_shown() {
    let cache = ProgressCache::default();
    let (task, old, new) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    put(&cache, task, old, report(80), Duration::ZERO);
    assert_eq!(cache.latest(task, Some(new)), None);
    assert_eq!(cache.latest(task, None), None);
    // A new lease starts its own count.
    assert!(put(&cache, task, new, report(5), Duration::from_hours(1)));
    cache.forget(task);
    assert_eq!(cache.latest(task, Some(new)), None);
}

#[test]
fn a_report_that_waits_becomes_due_and_leaves_the_cache_when_it_is_written() {
    let cache = ProgressCache::default();
    let (task, lease) = (Uuid::new_v4(), Uuid::new_v4());
    let long = Duration::from_hours(1);
    put(&cache, task, lease, report(1), long);
    cache.written(task, lease, &report(1));
    // A second report inside the interval waits.
    assert!(!put(&cache, task, lease, report(2), long));
    assert!(cache.due(long).is_empty());
    // It is kept while it waits, however often the cache is swept.
    assert_eq!(cache.sweep(Duration::ZERO, long), 0);
    // Its turn comes with the interval, without another call of the worker.
    let due = cache.due(Duration::ZERO);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].progress, report(2));
    assert_eq!(due[0].fence.lease_token, lease);

    cache.written(task, lease, &report(2));
    assert!(cache.due(Duration::ZERO).is_empty());
    // Inside the interval the entry still limits how often the task is
    // written; after it, the database says all the cache did.
    assert_eq!(cache.sweep(long, long), 0);
    assert_eq!(cache.held(), 1);
    assert_eq!(cache.sweep(Duration::ZERO, long), 1);
    assert_eq!(cache.held(), 0);
}

#[test]
fn a_newer_report_is_not_taken_for_written_with_an_older_one() {
    let cache = ProgressCache::default();
    let (task, lease) = (Uuid::new_v4(), Uuid::new_v4());
    put(&cache, task, lease, report(1), Duration::ZERO);
    // While the first report is on its way to the database, a second comes.
    put(&cache, task, lease, report(2), Duration::ZERO);
    cache.written(task, lease, &report(1));
    assert_eq!(cache.unwritten(task, lease), Some(report(2)));
    assert_eq!(cache.sweep(Duration::ZERO, Duration::from_hours(1)), 0);
}

#[test]
fn a_report_that_is_never_written_does_not_stay_for_ever() {
    let cache = ProgressCache::default();
    let long = Duration::from_hours(1);
    for _ in 0..1_000 {
        put(&cache, Uuid::new_v4(), Uuid::new_v4(), report(10), long);
    }
    assert_eq!(cache.held(), 1_000);
    // Young reports stay; past the bound they go, written or not.
    assert_eq!(cache.sweep(long, long), 0);
    assert_eq!(cache.sweep(long, Duration::ZERO), 1_000);
    assert_eq!(cache.held(), 0);
}

#[test]
fn the_report_of_an_ended_lease_is_dropped_and_a_newer_lease_keeps_its_own() {
    let cache = ProgressCache::default();
    let (task, old, new) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    put(&cache, task, old, report(80), Duration::ZERO);
    put(&cache, task, new, report(5), Duration::ZERO);
    // The write of the old lease found nothing: only its own report goes.
    cache.forget_lease(task, old);
    assert_eq!(cache.latest(task, Some(new)), Some(report(5)));
    cache.forget_lease(task, new);
    assert_eq!(cache.held(), 0);
}

/// A report made `secs` after the start of time.
fn report_at(percent: u8, secs: i64) -> Progress {
    Progress {
        reported_at: Some(OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(secs)),
        ..report(percent)
    }
}

#[test]
fn a_report_held_here_stands_in_only_while_it_is_the_later_one() {
    let cache = ProgressCache::default();
    let (task, lease) = (Uuid::new_v4(), Uuid::new_v4());
    let long = Duration::from_hours(1);
    put(&cache, task, lease, report_at(20, 100), long);

    // Nothing is stored yet, or an earlier report: the one held here is
    // the news.
    assert_eq!(
        cache.later_than(task, Some(lease), None),
        Some(report_at(20, 100))
    );
    assert_eq!(
        cache.later_than(task, Some(lease), Some(&report_at(10, 99))),
        Some(report_at(20, 100))
    );
    let undated = Progress {
        reported_at: None,
        ..report(10)
    };
    assert_eq!(
        cache.later_than(task, Some(lease), Some(&undated)),
        Some(report_at(20, 100))
    );

    // Another node wrote a later report of the same lease: the stored one
    // is shown, whatever its percentage.
    assert_eq!(
        cache.later_than(task, Some(lease), Some(&report_at(30, 101))),
        None
    );
    assert_eq!(
        cache.later_than(task, Some(lease), Some(&report_at(5, 101))),
        None
    );
    // The same report, already written.
    assert_eq!(
        cache.later_than(task, Some(lease), Some(&report_at(20, 100))),
        None
    );

    // A report of another lease, or of a task that is held by nobody, is
    // never shown.
    assert_eq!(cache.later_than(task, Some(Uuid::new_v4()), None), None);
    assert_eq!(cache.later_than(task, None, None), None);
    assert_eq!(cache.later_than(Uuid::new_v4(), Some(lease), None), None);
}
