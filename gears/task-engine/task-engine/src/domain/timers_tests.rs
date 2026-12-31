use super::*;

fn at(secs: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_800_000_000 + secs).expect("a time")
}

fn retry(strategy: BackoffKind, base: u32, max: u32, budget: u32) -> RetrySettings {
    RetrySettings {
        max_retries: 3,
        max_liveness_requeues: budget,
        strategy,
        base_interval_secs: base,
        max_interval_secs: max,
        jitter_factor: 0.0,
        non_retryable_codes: Vec::new(),
    }
}

fn settings(queue: Option<u32>, lifetime: Option<u32>) -> EffectiveSettings {
    EffectiveSettings {
        queue_timeout_secs: queue,
        assignment_timeout_secs: 30,
        execution_timeout_secs: 600,
        lease_secs: 60,
        lifetime_timeout_secs: lifetime,
        retry: retry(BackoffKind::Fixed, 0, 0, 20),
        retention_days: 30,
        priority: 100,
        registered: false,
        worker_lost_ends: false,
        worker_cancel: false,
    }
}

#[test]
fn timer_codes_are_stable() {
    for kind in [
        TimerKind::Queue,
        TimerKind::Lifetime,
        TimerKind::Sla,
        TimerKind::Scheduled,
    ] {
        assert_eq!(TimerKind::from_code(kind.code()), Some(kind));
    }
    assert_eq!(
        (
            TimerKind::Queue.code(),
            TimerKind::Lifetime.code(),
            TimerKind::Sla.code(),
            TimerKind::Scheduled.code()
        ),
        (1, 5, 6, 7)
    );
    assert_eq!(TimerKind::from_code(2), None);
    assert_eq!(TimerKind::Queue.expected_state(), Some(TaskState::Queued));
    assert_eq!(TimerKind::Lifetime.expected_state(), None);
}

#[test]
fn a_task_gets_the_timer_of_the_state_it_enters() {
    let (task, tenant) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let with_queue = settings(Some(120), None);
    let queued = entry_timer(
        task,
        tenant,
        TaskState::Queued,
        None,
        Some(&with_queue),
        at(0),
    );
    assert_eq!(
        queued.map(|timer| (timer.kind, timer.fires_at)),
        Some((TimerKind::Queue, at(120)))
    );
    let no_limit = settings(None, None);
    assert!(
        entry_timer(
            task,
            tenant,
            TaskState::Queued,
            None,
            Some(&no_limit),
            at(0)
        )
        .is_none()
    );
    assert!(entry_timer(task, tenant, TaskState::Queued, None, None, at(0)).is_none());
    let scheduled = entry_timer(
        task,
        tenant,
        TaskState::Scheduled,
        Some(at(50)),
        None,
        at(0),
    );
    assert_eq!(
        scheduled.map(|timer| (timer.kind, timer.fires_at)),
        Some((TimerKind::Scheduled, at(50)))
    );
    assert!(
        entry_timer(
            task,
            tenant,
            TaskState::Running,
            None,
            Some(&with_queue),
            at(0)
        )
        .is_none()
    );

    let lifelong = lifelong_timers(
        task,
        tenant,
        Some(at(900)),
        &settings(None, Some(3_600)),
        at(0),
    );
    let seen: Vec<_> = lifelong
        .iter()
        .map(|timer| (timer.kind, timer.fires_at))
        .collect();
    assert_eq!(
        seen,
        vec![(TimerKind::Lifetime, at(3_600)), (TimerKind::Sla, at(900))]
    );
    assert!(lifelong_timers(task, tenant, None, &settings(None, None), at(0)).is_empty());
}

#[test]
fn backoff_follows_its_strategy_and_its_cap() {
    let fixed = retry(BackoffKind::Fixed, 10, 0, 0);
    assert_eq!((backoff_secs(&fixed, 1), backoff_secs(&fixed, 5)), (10, 10));
    let linear = retry(BackoffKind::Linear, 10, 25, 0);
    assert_eq!(
        (
            backoff_secs(&linear, 1),
            backoff_secs(&linear, 2),
            backoff_secs(&linear, 3)
        ),
        (10, 20, 25)
    );
    let exponential = retry(BackoffKind::Exponential, 2, 0, 0);
    assert_eq!(
        (
            backoff_secs(&exponential, 1),
            backoff_secs(&exponential, 2),
            backoff_secs(&exponential, 4),
            backoff_secs(&exponential, 200)
        ),
        (2, 4, 16, u32::MAX)
    );
    // The random part adds at most its share and never makes the delay shorter.
    assert_eq!(jittered_secs(100, 0.0, 7), 100);
    for chance in 0..500 {
        let delay = jittered_secs(100, 0.2, chance);
        assert!((100..=120).contains(&delay), "{delay}");
    }
    assert_eq!(jittered_secs(0, 0.5, 9), 0);
}

#[test]
fn a_lost_lease_ends_the_same_way_whoever_finds_it() {
    let policy = retry(BackoffKind::Fixed, 5, 0, 2);
    let facts = |state, deadline, requeues| LeaseFacts {
        state,
        execution_deadline: deadline,
        liveness_requeues: requeues,
        retry: Some(&policy),
        worker_lost_ends: false,
        chance: 0,
    };
    let now = at(100);
    // A lost worker: the task runs again while the budget lasts.
    for cause in [
        LeaseEndCause::SessionExpired,
        LeaseEndCause::AssignmentTimeout,
    ] {
        assert_eq!(
            lease_end(&facts(TaskState::Claimed, None, 0), cause, now),
            LeaseEnd::Requeue { delay_secs: 5 }
        );
        assert_eq!(
            lease_end(&facts(TaskState::Running, Some(at(200)), 1), cause, now),
            LeaseEnd::Requeue { delay_secs: 5 }
        );
        assert_eq!(
            lease_end(&facts(TaskState::Running, Some(at(200)), 2), cause, now),
            LeaseEnd::TimedOut { cause }
        );
        // A run past its execution deadline is timed out, whatever found it
        // and however much budget is left.
        assert_eq!(
            lease_end(&facts(TaskState::Running, Some(at(100)), 0), cause, now),
            LeaseEnd::TimedOut {
                cause: LeaseEndCause::ExecutionTimeout
            }
        );
    }
    // A claimed task has not run: its execution deadline does not count.
    assert_eq!(
        lease_end(
            &facts(TaskState::Claimed, Some(at(1)), 0),
            LeaseEndCause::SessionExpired,
            now
        ),
        LeaseEnd::Requeue { delay_secs: 5 }
    );
    // No limit, and no readable policy.
    let unlimited = retry(BackoffKind::Fixed, 0, 0, 0);
    let endless = LeaseFacts {
        state: TaskState::Running,
        execution_deadline: None,
        liveness_requeues: 10_000,
        retry: Some(&unlimited),
        worker_lost_ends: false,
        chance: 0,
    };
    assert_eq!(
        lease_end(&endless, LeaseEndCause::SessionExpired, now),
        LeaseEnd::Requeue { delay_secs: 0 }
    );
    let unreadable = LeaseFacts {
        liveness_requeues: RetrySettings::DEFAULT_LIVENESS_REQUEUES,
        retry: None,
        ..endless
    };
    assert_eq!(
        lease_end(&unreadable, LeaseEndCause::SessionExpired, now),
        LeaseEnd::TimedOut {
            cause: LeaseEndCause::SessionExpired
        }
    );
}

#[test]
fn a_lost_worker_ends_a_task_that_must_not_run_twice() {
    let policy = retry(BackoffKind::Fixed, 5, 0, 20);
    let facts = |state, deadline| LeaseFacts {
        state,
        execution_deadline: deadline,
        liveness_requeues: 0,
        retry: Some(&policy),
        worker_lost_ends: true,
        chance: 0,
    };
    let now = at(100);
    for cause in [
        LeaseEndCause::SessionExpired,
        LeaseEndCause::AssignmentTimeout,
    ] {
        // The whole budget is left, and still the task ends.
        assert_eq!(
            lease_end(&facts(TaskState::Claimed, None), cause, now),
            LeaseEnd::TimedOut { cause }
        );
        assert_eq!(
            lease_end(&facts(TaskState::Running, Some(at(200))), cause, now),
            LeaseEnd::TimedOut { cause }
        );
        // A run past its deadline keeps its own cause.
        assert_eq!(
            lease_end(&facts(TaskState::Running, Some(at(100))), cause, now),
            LeaseEnd::TimedOut {
                cause: LeaseEndCause::ExecutionTimeout
            }
        );
    }
}

#[test]
fn the_kinds_the_scan_reads_are_all_the_kinds_this_version_fires() {
    // A kind that is fired but not read would never fire: the read of due
    // timers takes only the known codes.
    let known = TimerKind::known_codes();
    let fired: Vec<i16> = (i16::MIN..=i16::MAX)
        .filter(|code| TimerKind::from_code(*code).is_some())
        .collect();
    let mut read = known.clone();
    read.sort_unstable();
    assert_eq!(read, fired);
    for kind in TimerKind::ALL {
        assert_eq!(TimerKind::from_code(kind.code()), Some(kind));
        // This match does not compile when a kind is added: add the kind
        // to `TimerKind::ALL` and to `from_code` with it.
        match kind {
            TimerKind::Queue
            | TimerKind::Lifetime
            | TimerKind::Sla
            | TimerKind::Scheduled
            | TimerKind::Wait
            | TimerKind::CancelGrace => {}
        }
    }
    // The codes the contract keeps for kinds of later versions are not
    // among them.
    assert!(!known.contains(&12));
}
