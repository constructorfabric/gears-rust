//! The parts of the worker runtime that need no engine. The runtime as a
//! whole is tested over the engine, in the tests of the engine crate.

use super::*;

const OWN: Duration = Duration::from_secs(7);

fn session() -> Session {
    Session {
        id: Uuid::new_v4(),
        domain: DomainId("default".to_owned()),
        beat_every: None,
        alive_until: None,
    }
}

fn secs(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

const BEAT: Renewed = Renewed::ByBeat;
const CLAIM: Renewed = Renewed::ByClaim;

#[test]
fn a_session_lives_for_three_of_the_intervals_the_engine_asked_for() {
    let at = Instant::now();
    for by in [BEAT, CLAIM] {
        let mut session = session();
        session.renew(Some(secs(10)), at, OWN, by);
        assert_eq!(session.beat_every, Some(secs(10)));
        assert_eq!(session.alive_until, Some(at + secs(30)));
    }
}

#[test]
fn an_engine_that_names_no_interval_is_taken_to_keep_three_of_the_workers_own() {
    let at = Instant::now();
    let mut session = session();
    session.renew(None, at, OWN, CLAIM);
    assert_eq!(session.beat_every, None);
    assert_eq!(session.alive_until, Some(at + secs(21)));
    // What the engine said before stays when a later answer says nothing.
    session.renew(Some(secs(2)), at, OWN, BEAT);
    session.renew(None, at + secs(1), OWN, BEAT);
    assert_eq!(session.beat_every, Some(secs(2)));
    assert_eq!(session.alive_until, Some(at + secs(7)));
}

#[test]
fn every_heartbeat_moves_the_end_of_the_session_and_an_older_answer_never_moves_it_back() {
    let at = Instant::now();
    let mut session = session();
    session.renew(Some(secs(10)), at, OWN, BEAT);
    session.renew(Some(secs(10)), at + secs(8), OWN, BEAT);
    assert_eq!(session.alive_until, Some(at + secs(38)));
    // The answer of a heartbeat that was sent before the one whose answer
    // came first.
    session.renew(Some(secs(10)), at + secs(3), OWN, BEAT);
    assert_eq!(session.alive_until, Some(at + secs(38)));
}

#[test]
fn the_answer_of_a_claim_never_moves_a_known_end_of_the_session_to_later() {
    let at = Instant::now();
    let mut session = session();
    session.renew(Some(secs(10)), at, OWN, BEAT);
    // The engine renewed the session for this claim some time before its
    // answer came, and the worker does not know how long before. Counting
    // the lease from the answer would make it too long.
    session.renew(Some(secs(10)), at + secs(8), OWN, CLAIM);
    assert_eq!(session.alive_until, Some(at + secs(30)));
    // The next heartbeat moves it.
    session.renew(Some(secs(10)), at + secs(9), OWN, BEAT);
    assert_eq!(session.alive_until, Some(at + secs(39)));
}

#[test]
fn a_shorter_lease_ends_the_session_sooner_and_a_lease_never_grows() {
    let at = Instant::now();
    let mut session = session();
    session.renew(Some(secs(10)), at, OWN, BEAT);
    // A claim took a task with a short lease: the session has it now, and
    // the engine counts it from that claim.
    session.renew(Some(secs(3)), at + secs(1), OWN, CLAIM);
    assert_eq!(session.beat_every, Some(secs(3)));
    assert_eq!(session.alive_until, Some(at + secs(10)));
    // An answer that still names the long lease does not bring it back.
    session.renew(Some(secs(10)), at + secs(2), OWN, BEAT);
    assert_eq!(session.beat_every, Some(secs(3)));
    assert_eq!(session.alive_until, Some(at + secs(11)));
    // A heartbeat can be the first to tell of the shorter lease.
    let mut session = self::session();
    session.renew(Some(secs(10)), at, OWN, BEAT);
    session.renew(Some(secs(3)), at + secs(1), OWN, BEAT);
    assert_eq!(session.alive_until, Some(at + secs(10)));
}

#[test]
fn a_session_the_worker_gave_up_lives_again_when_the_engine_renews_it() {
    let at = Instant::now();
    for by in [BEAT, CLAIM] {
        let mut session = session();
        session.renew(Some(secs(10)), at, OWN, BEAT);
        session.alive_until = None;
        session.renew(Some(secs(10)), at + secs(40), OWN, by);
        assert_eq!(session.alive_until, Some(at + secs(70)));
    }
}

#[test]
fn an_interval_no_engine_can_mean_is_cut_to_what_a_worker_can_run_with() {
    let at = Instant::now();
    let mut session = session();
    session.renew(Some(Duration::MAX), at, OWN, BEAT);
    assert_eq!(session.beat_every, Some(HEARTBEAT_INTERVAL_MAX));
    assert_eq!(
        session.alive_until,
        Some(at + HEARTBEAT_INTERVAL_MAX * BEATS_IN_A_LEASE)
    );
    // No interval at all would be heartbeats back to back, and a session
    // that is out of time at once.
    let mut session = self::session();
    session.renew(Some(Duration::ZERO), at, OWN, CLAIM);
    assert_eq!(session.beat_every, Some(HEARTBEAT_INTERVAL_MIN));
    assert_eq!(
        session.alive_until,
        Some(at + HEARTBEAT_INTERVAL_MIN * BEATS_IN_A_LEASE)
    );
}

#[test]
fn only_the_word_of_the_engine_about_this_session_says_that_it_is_gone() {
    let id = Uuid::new_v4();
    let named = |name: &str| {
        crate::TaskResource::not_found("no such worker session")
            .with_resource(name.to_owned())
            .create()
    };
    assert!(says_no_such_session(&named(&id.to_string()), id));
    // Another session, or another thing that was not found.
    assert!(!says_no_such_session(
        &named(&Uuid::new_v4().to_string()),
        id
    ));
    // A `404` that did not come from the engine (a proxy, an engine that
    // is restarting): the client names its resource `unknown`.
    assert!(!says_no_such_session(&named("unknown"), id));
}

fn held_in(session_id: Uuid) -> Held {
    Held {
        lease: Lease {
            task_id: Uuid::new_v4(),
            domain: DomainId("default".to_owned()),
            session_id,
            lease_token: Uuid::new_v4(),
            lease_epoch: 1,
            attempt: 1,
            deadline: time::OffsetDateTime::UNIX_EPOCH,
            lost: CancellationToken::new(),
        },
        signals: Signals::new(),
    }
}

#[test]
fn giving_a_session_up_stops_its_tasks_and_not_those_of_another_session() {
    let (old, new) = (Uuid::new_v4(), Uuid::new_v4());
    let mut held = HashMap::new();
    for session_id in [old, old, new] {
        let task = held_in(session_id);
        held.insert(task.lease.task_id, task);
    }
    assert_eq!(lose_those_of(&held, old), 2);
    for task in held.values() {
        assert_eq!(task.lease.lost.is_cancelled(), task.lease.session_id == old);
        // The engine said nothing: each of these tasks is given back.
        assert!(!task.signals.gone.is_cancelled());
    }
    // A second time tells nobody anew.
    assert_eq!(lose_those_of(&held, old), 0);
}

#[test]
fn a_config_the_worker_cannot_run_with_is_put_right() {
    let asked = WorkerConfig {
        concurrency: 0,
        heartbeat_interval: Duration::ZERO,
        ..WorkerConfig::new(vec!["q".to_owned()], "w")
    };
    let used = asked.usable();
    assert_eq!(
        (used.concurrency, used.heartbeat_interval),
        (1, HEARTBEAT_INTERVAL_MIN)
    );
    let endless = WorkerConfig {
        heartbeat_interval: Duration::MAX,
        ..WorkerConfig::new(vec!["q".to_owned()], "w")
    };
    assert_eq!(endless.usable().heartbeat_interval, HEARTBEAT_INTERVAL_MAX);
    // A config that works is left as it is.
    let fine = WorkerConfig::new(vec!["q".to_owned()], "w").usable();
    assert_eq!(
        (fine.concurrency, fine.heartbeat_interval),
        (4, Duration::from_secs(10))
    );
}

#[test]
fn a_lease_the_engine_ended_fires_both_signals_and_a_handle_of_it_hears_them() {
    let signals = Signals::new();
    let lost = CancellationToken::new();
    let lease = Lease {
        task_id: Uuid::new_v4(),
        domain: DomainId("default".to_owned()),
        session_id: Uuid::new_v4(),
        lease_token: Uuid::new_v4(),
        lease_epoch: 1,
        attempt: 1,
        deadline: time::OffsetDateTime::UNIX_EPOCH,
        lost: lost.clone(),
    };
    // A handle shares the signal of the lease it was made of.
    let handle = handle_of(&lease);
    signals.over(&handle);
    assert!(signals.gone.is_cancelled() && lost.is_cancelled());
    assert!(!signals.cancel.is_cancelled() && !signals.pause.is_cancelled());
}

fn millis(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

#[test]
fn a_wait_is_spread_by_a_fifth_to_either_side() {
    assert_eq!(spread(secs(10), 0), secs(8));
    assert_eq!(spread(secs(10), 200), secs(10));
    assert_eq!(spread(secs(10), 400), secs(12));
    // Any number is a roll.
    for roll in [401, 12_345, u64::MAX] {
        let wait = spread(secs(10), roll);
        assert!((secs(8)..=secs(12)).contains(&wait), "{roll}: {wait:?}");
    }
    // Two rolls of the worker differ, so two workers do not wait in step.
    let rolls: std::collections::HashSet<u64> = (0..16).map(|_| roll()).collect();
    assert!(rolls.len() > 1);
}

#[test]
fn the_wait_after_a_claim_that_failed_grows_and_has_an_end() {
    // The middle roll leaves a wait as it is.
    let wait = |failed| wait_after_failure(failed, None, 200);
    assert_eq!(wait(1), secs(1));
    assert_eq!(wait(2), secs(2));
    assert_eq!(wait(3), secs(4));
    assert_eq!(wait(5), secs(16));
    assert_eq!(wait(6), CLAIM_BACKOFF_MAX);
    assert_eq!(wait(u32::MAX), CLAIM_BACKOFF_MAX);
    // It is spread, so a fleet does not come back in step.
    assert_eq!(wait_after_failure(2, None, 0), millis(1_600));
    assert_eq!(wait_after_failure(2, None, 400), millis(2_400));
}

#[test]
fn the_engine_can_ask_for_a_longer_wait_after_a_failure_but_not_for_ever() {
    assert_eq!(wait_after_failure(1, Some(secs(20)), 200), secs(20));
    // Advice that is shorter than the wait of the worker does not cut it.
    assert_eq!(wait_after_failure(4, Some(secs(1)), 200), secs(8));
    assert_eq!(
        wait_after_failure(1, Some(secs(86_400)), 200),
        CLAIM_RETRY_AFTER_MAX
    );
}

#[test]
fn only_a_wrong_request_ends_the_claims_of_a_worker() {
    // The worker id comes from the config of the worker and from nothing
    // else: no later claim is any better.
    let wrong_id = crate::TaskResource::invalid_argument()
        .with_field_violation("worker_id", "must be 1 to 128 characters", "INVALID_VALUE")
        .create();
    assert!(never_passes(&wrong_id));
    // A queue can be registered after the worker started, its settings
    // can be put right, and the limit of a batch can be raised.
    let unknown_queue = crate::TaskResource::invalid_argument()
        .with_field_violation("queues", "unknown queue q", "UNKNOWN_QUEUE")
        .create();
    let refused_queue = crate::TaskResource::invalid_argument()
        .with_field_violation("queues", "the queue q cannot be used", "INVALID_VALUE")
        .create();
    let too_many = crate::TaskResource::invalid_argument()
        .with_field_violation("max_tasks", "must be between 1 and 32", "INVALID_VALUE")
        .create();
    for error in [&unknown_queue, &refused_queue, &too_many] {
        assert!(!never_passes(error), "{error:?}");
        assert!(needs_somebody(error), "{error:?}");
    }
    // A policy can come later and a credential can be renewed: the worker
    // goes on, and says loudly that somebody has to act.
    let denied = crate::TaskResource::permission_denied()
        .with_reason("NOT_ALLOWED")
        .create();
    let unknown_caller = crate::CanonicalError::unauthenticated()
        .with_reason("NO_TOKEN")
        .create();
    for error in [&denied, &unknown_caller] {
        assert!(!never_passes(error), "{error:?}");
        assert!(needs_somebody(error), "{error:?}");
    }
    let away = crate::CanonicalError::service_unavailable().create();
    assert!(!never_passes(&away));
    assert!(!needs_somebody(&away));
}

#[test]
fn a_queue_at_its_limit_is_no_failure_of_a_claim() {
    let limit = crate::TaskResource::resource_exhausted("only tasks at a limit")
        .with_quota_violation(
            "CONCURRENCY_LIMIT",
            "a concurrency limit holds the tasks back",
        )
        .create();
    assert!(at_the_limit(&limit));
    assert!(!never_passes(&limit));
    // A node that sheds load is a failure: the worker backs off.
    let shed = crate::TaskResource::resource_exhausted("the node is full")
        .with_quota_violation("NODE_OVERLOADED", "too many requests")
        .create();
    assert!(!at_the_limit(&shed));
    assert!(!at_the_limit(
        &crate::CanonicalError::service_unavailable().create()
    ));
}

#[test]
fn the_advice_of_an_empty_claim_is_followed_but_not_for_ever() {
    let wait = |advised| wait_after_nothing(Some(advised), Duration::ZERO, secs(20), 0);
    assert_eq!(wait(secs(5)), secs(5));
    // Longer than the claim wait is fine: a fleet that only checks in is
    // told to stay away for long.
    assert_eq!(wait(secs(120)), secs(120));
    assert_eq!(wait(secs(86_400)), CLAIM_RETRY_AFTER_MAX);
    // Advice of no time is no advice: the turn still has its pace.
    assert_eq!(
        wait_after_nothing(Some(Duration::ZERO), Duration::ZERO, secs(20), 200),
        wait_after_nothing(None, Duration::ZERO, secs(20), 200),
    );
    assert!(wait(Duration::ZERO) >= millis(800));
}

#[test]
fn an_empty_claim_with_no_advice_is_not_followed_by_the_next_one_at_once() {
    let wait = |took, claim_wait| wait_after_nothing(None, took, claim_wait, 200);
    // The answer came at once: the turn is filled up to its pace.
    assert_eq!(wait(millis(5), secs(20)), millis(995));
    // A claim that waited its time at the engine needs no pause.
    assert_eq!(wait(secs(20), secs(20)), Duration::ZERO);
    assert_eq!(wait(secs(2), secs(20)), Duration::ZERO);
    // A worker that asks for a short wait is not slowed down beyond it.
    assert_eq!(wait(millis(100), millis(100)), Duration::ZERO);
    assert_eq!(wait(millis(1), millis(100)), millis(99));
    // One that does not wait at the engine at all still has a pace.
    assert_eq!(wait(Duration::ZERO, Duration::ZERO), EMPTY_CLAIM_PACE);
    // The pause is spread too.
    assert_eq!(
        wait_after_nothing(None, Duration::ZERO, secs(20), 0),
        millis(800)
    );
}
