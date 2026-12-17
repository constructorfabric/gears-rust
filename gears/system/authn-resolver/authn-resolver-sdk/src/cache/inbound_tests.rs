#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use toolkit_canonical_errors::CanonicalError;

use tracing::Instrument as _;
use tracing_test::traced_test;

use super::super::CachedAuthNResolver;
use super::super::fake::{Fake, TestTime, cached, ctx, identity, parked, poison, settle, within};
use crate::contract::AuthNResolverApi;
use crate::error::{Rejection, RejectionReason};
use crate::models::{
    AuthenticationOutcome, AuthenticationRequest, AuthenticationResult, CachePolicy,
};
use crate::options::AuthNClientOptions;

const SECONDS: fn(u64) -> Duration = Duration::from_secs;

fn options(value: &serde_json::Value) -> AuthNClientOptions {
    serde_json::from_value(json!({ "cache": { "inbound": value } })).expect("options")
}

fn authenticated(subject: u128, cache: CachePolicy) -> AuthenticationOutcome {
    AuthenticationOutcome::Authenticated(AuthenticationResult::new(identity(subject), cache))
}

fn request(token: &str) -> AuthenticationRequest {
    AuthenticationRequest::new(token)
}

/// The subject and the policy of a success; panics with a fixed text otherwise.
fn success(outcome: Result<AuthenticationOutcome, CanonicalError>) -> (u128, CachePolicy) {
    match outcome {
        Ok(AuthenticationOutcome::Authenticated(result)) => {
            (result.security_context.subject_id.as_u128(), result.cache)
        }
        _ => panic!("expected an authenticated outcome"),
    }
}

// Hold the load directly so the transport's own discovery deadline cannot fire first.
#[tokio::test(start_paused = true)]
async fn default_inbound_budget_leaves_room_for_the_http_timeout() {
    for (timeout, budget) in [(None, SECONDS(35)), (Some(SECONDS(45)), SECONDS(50))] {
        let fake = Fake::new();
        fake.mock
            .authenticate_returns(Ok(authenticated(1, CachePolicy::NoStore)));
        fake.hold();
        let cache = CachedAuthNResolver::with_defaults(fake, timeout);
        let start = tokio::time::Instant::now();
        assert!(matches!(
            within(cache.authenticate(ctx(), request("t"))).await,
            Err(CanonicalError::ServiceUnavailable { .. })
        ));
        assert_eq!(start.elapsed(), budget);
    }
}

#[tokio::test(start_paused = true)]
async fn a_timed_out_load_wakes_all_waiters_and_releases_its_slot() {
    let fake = Fake::new();
    fake.mock
        .authenticate_returns(Ok(authenticated(1, CachePolicy::MaxAge(SECONDS(60)))));
    fake.hold();
    let cache = cached(
        &fake,
        &options(&json!({"max_in_flight": 1, "acquisition_timeout": "2s"})),
        TestTime::start(),
    );
    let first = parked(cache.authenticate(ctx(), request("t")));
    let second = parked(cache.authenticate(ctx(), request("t")));
    let start = tokio::time::Instant::now();
    for call in [first, second] {
        assert!(matches!(
            within(call).await,
            Err(CanonicalError::ServiceUnavailable { .. })
        ));
    }
    assert_eq!(start.elapsed(), SECONDS(2));
    assert_eq!(fake.mock.authenticate_call_count(), 1);
    fake.release(1);
    assert_eq!(
        success(within(cache.authenticate(ctx(), request("t"))).await).0,
        1
    );
    assert_eq!(fake.mock.authenticate_call_count(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_result_is_reused_for_its_max_age_and_answers_the_remainder() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock
        .authenticate_returns(Ok(authenticated(1, CachePolicy::MaxAge(SECONDS(30)))));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);

    let first = success(cache.authenticate(ctx(), request("t")).await);
    tokio::time::advance(SECONDS(10)).await;
    let second = success(cache.authenticate(ctx(), request("t")).await);
    tokio::time::advance(SECONDS(21)).await;
    let _third = success(cache.authenticate(ctx(), request("t")).await);

    assert_eq!(first, (1, CachePolicy::MaxAge(SECONDS(30))));
    assert_eq!(second, (1, CachePolicy::MaxAge(SECONDS(20))));
    assert_eq!(fake.mock.authenticate_call_count(), 2, "reloaded after 30s");
}

#[tokio::test(start_paused = true)]
async fn reuse_is_bounded_by_max_ttl_and_expires_at() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock
        .authenticate_returns(Ok(authenticated(1, CachePolicy::MaxAge(SECONDS(60)))));
    let cache = cached(&fake, &options(&json!({ "max_ttl": "20s" })), time);
    let first = success(cache.authenticate(ctx(), request("ttl")).await);
    tokio::time::advance(SECONDS(21)).await;
    drop(cache.authenticate(ctx(), request("ttl")).await);
    assert_eq!(first.1, CachePolicy::MaxAge(SECONDS(20)));
    assert_eq!(fake.mock.authenticate_call_count(), 2, "max_ttl ends reuse");

    let (fake, time) = (Fake::new(), TestTime::start());
    let expires_at = time.wall_in(SECONDS(10));
    fake.mock.on_authenticate(move |_| {
        Ok(AuthenticationOutcome::Authenticated(
            AuthenticationResult::new(
                identity(1).with_expires_at(expires_at),
                CachePolicy::MaxAge(SECONDS(60)),
            ),
        ))
    });
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    let first = success(cache.authenticate(ctx(), request("exp")).await);
    tokio::time::advance(SECONDS(5)).await;
    let second = success(cache.authenticate(ctx(), request("exp")).await);
    assert_eq!(first.1, CachePolicy::MaxAge(SECONDS(10)));
    assert_eq!(second.1, CachePolicy::MaxAge(SECONDS(5)));
    assert_eq!(fake.mock.authenticate_call_count(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_success_past_its_expiry_is_never_handed_out() {
    let (fake, time) = (Fake::new(), TestTime::start());
    let expired = time.wall_ago(SECONDS(1));
    fake.mock.on_authenticate(move |_| {
        Ok(AuthenticationOutcome::Authenticated(
            AuthenticationResult::new(
                identity(1).with_expires_at(expired),
                CachePolicy::MaxAge(SECONDS(60)),
            ),
        ))
    });
    let cache = cached(&fake, &AuthNClientOptions::default(), time);

    for _ in 0..2 {
        let outcome = cache.authenticate(ctx(), request("old")).await;
        assert!(
            matches!(outcome, Ok(AuthenticationOutcome::Rejected(r)) if r.reason == RejectionReason::Expired),
            "expected rejected/expired"
        );
    }
    assert_eq!(fake.mock.authenticate_call_count(), 2, "never stored");
}

#[tokio::test(start_paused = true)]
async fn no_store_rejections_and_errors_are_not_cached() {
    let answers: [Result<AuthenticationOutcome, CanonicalError>; 3] = [
        Ok(authenticated(1, CachePolicy::NoStore)),
        Ok(AuthenticationOutcome::Rejected(Rejection::new(
            RejectionReason::Invalid,
        ))),
        Err(CanonicalError::service_unavailable().create()),
    ];
    for answer in answers {
        let (fake, time) = (Fake::new(), TestTime::start());
        fake.mock.authenticate_returns(answer);
        let cache = cached(&fake, &AuthNClientOptions::default(), time);

        drop(cache.authenticate(ctx(), request("t")).await);
        drop(cache.authenticate(ctx(), request("t")).await);

        assert_eq!(fake.mock.authenticate_call_count(), 2);
    }
}

fn denied(age: Duration) -> AuthenticationOutcome {
    AuthenticationOutcome::Rejected(
        Rejection::new(RejectionReason::Invalid).with_cache(CachePolicy::MaxAge(age)),
    )
}

fn denial_policy(outcome: Result<AuthenticationOutcome, CanonicalError>) -> CachePolicy {
    match outcome {
        Ok(AuthenticationOutcome::Rejected(r)) if r.reason == RejectionReason::Invalid => r.cache,
        _ => panic!("expected invalid bearer"),
    }
}

#[tokio::test(start_paused = true)]
async fn rejection_reuse_ends_at_the_earliest_ceiling_from_rpc_start() {
    for (settings, age, bound) in [
        (json!({}), 60, 30),
        (json!({}), 10, 10),
        (json!({"negative": {"max_ttl": "12s"}}), 60, 12),
        (
            json!({"max_ttl": "8s", "negative": {"max_ttl": "20s"}}),
            60,
            8,
        ),
    ] {
        let fake = Fake::new();
        fake.mock.authenticate_returns(Ok(denied(SECONDS(age))));
        let cache = Arc::new(cached(&fake, &options(&settings), TestTime::start()));
        fake.hold();
        let first = tokio::spawn({
            let cache = Arc::clone(&cache);
            async move { cache.authenticate(ctx(), request("bad")).await }
        });
        settle().await;
        tokio::time::advance(SECONDS(2)).await;
        fake.release(2);
        assert_eq!(
            denial_policy(first.await.unwrap()),
            CachePolicy::MaxAge(SECONDS(bound - 2))
        );
        tokio::time::advance(SECONDS(1)).await;
        assert_eq!(
            denial_policy(cache.authenticate(ctx(), request("bad")).await),
            CachePolicy::MaxAge(SECONDS(bound - 3))
        );
        assert_eq!(fake.mock.authenticate_call_count(), 1);
        tokio::time::advance(SECONDS(bound - 3)).await;
        fake.mock
            .authenticate_returns(Ok(authenticated(2, CachePolicy::NoStore)));
        assert_eq!(
            success(cache.authenticate(ctx(), request("bad")).await).0,
            2
        );
    }
}

#[tokio::test(start_paused = true)]
async fn zero_negative_ttl_only_disables_rejections() {
    for (settings, successes) in [
        (json!({"negative":{"max_ttl":"0s"}}), 1),
        (json!({"max_ttl":"0s"}), 2),
    ] {
        let fake = Fake::new();
        let cache = cached(&fake, &options(&settings), TestTime::start());
        fake.mock.authenticate_returns(Ok(denied(SECONDS(10))));
        for _ in 0..2 {
            assert_eq!(
                denial_policy(cache.authenticate(ctx(), request("bad")).await),
                CachePolicy::NoStore
            );
        }
        assert_eq!(fake.mock.authenticate_call_count(), 2);
        fake.mock
            .authenticate_returns(Ok(authenticated(1, CachePolicy::MaxAge(SECONDS(60)))));
        for _ in 0..2 {
            assert_eq!(success(cache.authenticate(ctx(), request("ok")).await).0, 1);
        }
        assert_eq!(fake.mock.authenticate_call_count(), 2 + successes);
    }
}

#[tokio::test(start_paused = true)]
async fn rejected_tokens_evict_only_the_least_recently_used_rejection() {
    let fake = Fake::new();
    let cache = cached(
        &fake,
        &options(&json!({"max_entries":1,"negative":{"max_entries":2}})),
        TestTime::start(),
    );
    fake.mock
        .authenticate_returns(Ok(authenticated(1, CachePolicy::MaxAge(SECONDS(60)))));
    assert_eq!(success(cache.authenticate(ctx(), request("ok")).await).0, 1);
    fake.mock.authenticate_returns(Ok(denied(SECONDS(30))));
    for token in ["a", "b", "a", "c", "a"] {
        denial_policy(cache.authenticate(ctx(), request(token)).await);
    }
    assert_eq!(success(cache.authenticate(ctx(), request("ok")).await).0, 1);
    assert_eq!(fake.mock.authenticate_call_count(), 4);
    denial_policy(cache.authenticate(ctx(), request("b")).await);
    assert_eq!(fake.mock.authenticate_call_count(), 5);
}

#[tokio::test(start_paused = true)]
async fn fresh_can_reverse_either_cached_verdict() {
    let fake = Fake::new();
    let cache = cached(&fake, &AuthNClientOptions::default(), TestTime::start());
    fake.mock.authenticate_returns(Ok(denied(SECONDS(30))));
    denial_policy(cache.authenticate(ctx(), request("t")).await);
    fake.mock
        .authenticate_returns(Ok(authenticated(1, CachePolicy::MaxAge(SECONDS(60)))));
    for fresh in [true, false] {
        assert_eq!(
            success(
                cache
                    .authenticate(ctx(), request("t").with_fresh(fresh))
                    .await
            )
            .0,
            1
        );
    }
    fake.mock.authenticate_returns(Ok(denied(SECONDS(30))));
    for fresh in [true, false] {
        denial_policy(
            cache
                .authenticate(ctx(), request("t").with_fresh(fresh))
                .await,
        );
    }
    assert_eq!(fake.mock.authenticate_call_count(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_superseded_verdict_cannot_displace_or_outlive_a_fresh_reversal() {
    for old_rejected in [true, false] {
        let fake = Fake::new();
        fake.mock.on_authenticate(move |req| {
            Ok(if req.fresh == old_rejected {
                authenticated(1, CachePolicy::MaxAge(SECONDS(60)))
            } else {
                denied(SECONDS(30))
            })
        });
        fake.hold_plain();
        let cache = cached(&fake, &AuthNClientOptions::default(), TestTime::start());
        let old = parked(cache.authenticate(ctx(), request("t")));
        settle().await;
        let fresh = cache
            .authenticate(ctx(), request("t").with_fresh(true))
            .await;
        fake.release(1);
        let late = within(old).await;
        let hit = within(cache.authenticate(ctx(), request("t"))).await;
        if old_rejected {
            assert_eq!(denial_policy(late), CachePolicy::NoStore);
            assert_eq!(success(hit), success(fresh));
        } else {
            assert_eq!(success(late).1, CachePolicy::NoStore);
            assert_eq!(denial_policy(hit), denial_policy(fresh));
        }
        assert_eq!(fake.mock.authenticate_call_count(), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn joined_callers_receive_only_the_remaining_rejection_lifetime() {
    let fake = Fake::new();
    fake.mock.authenticate_returns(Ok(denied(SECONDS(10))));
    let cache = cached(&fake, &AuthNClientOptions::default(), TestTime::start());
    let first = parked(cache.authenticate(ctx(), request("t")));
    let second = parked(cache.authenticate(ctx(), request("t")));
    let last = parked(cache.authenticate(ctx(), request("t")));
    assert_eq!(denial_policy(first.await), CachePolicy::MaxAge(SECONDS(10)));
    tokio::time::advance(SECONDS(3)).await;
    assert_eq!(denial_policy(second.await), CachePolicy::MaxAge(SECONDS(7)));
    tokio::time::advance(SECONDS(7)).await;
    assert_eq!(denial_policy(last.await), CachePolicy::NoStore);
    assert_eq!(fake.mock.authenticate_call_count(), 1);
}

#[tokio::test(start_paused = true)]
async fn recovery_drops_stored_rejections_and_fences_pending_ones() {
    let fake = Fake::new();
    fake.mock.authenticate_returns(Ok(denied(SECONDS(30))));
    let cache = cached(&fake, &AuthNClientOptions::default(), TestTime::start());
    denial_policy(cache.authenticate(ctx(), request("stored")).await);
    fake.hold_plain();
    let pending = parked(cache.authenticate(ctx(), request("pending")));
    settle().await;
    poison(&cache.inbound.shared.state);
    fake.release(3);
    assert_eq!(denial_policy(within(pending).await), CachePolicy::NoStore);
    fake.mock
        .authenticate_returns(Ok(authenticated(2, CachePolicy::NoStore)));
    for token in ["stored", "pending"] {
        assert_eq!(
            success(within(cache.authenticate(ctx(), request(token))).await).0,
            2
        );
    }
    assert_eq!(fake.mock.authenticate_call_count(), 4);
}

#[tokio::test(start_paused = true)]
async fn a_zero_max_ttl_disables_the_cache() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock
        .authenticate_returns(Ok(authenticated(1, CachePolicy::MaxAge(SECONDS(30)))));
    let cache = cached(&fake, &options(&json!({ "max_ttl": "0s" })), time);

    let first = success(cache.authenticate(ctx(), request("t")).await);
    drop(cache.authenticate(ctx(), request("t")).await);

    assert_eq!(
        first.1,
        CachePolicy::NoStore,
        "nothing downstream may reuse it"
    );
    assert_eq!(fake.mock.authenticate_call_count(), 2);
}

#[tokio::test(start_paused = true)]
async fn concurrent_calls_share_one_load_that_survives_a_cancelled_caller() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock
        .authenticate_returns(Ok(authenticated(1, CachePolicy::MaxAge(SECONDS(30)))));
    fake.hold();
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));

    let first = tokio::spawn({
        let cache = Arc::clone(&cache);
        async move { cache.authenticate(ctx(), request("t")).await }
    });
    settle().await;
    let waiters: Vec<_> = (0..4)
        .map(|_| {
            let cache = Arc::clone(&cache);
            tokio::spawn(async move { cache.authenticate(ctx(), request("t")).await })
        })
        .collect();
    settle().await;
    first.abort();
    fake.release(1);

    for waiter in waiters {
        assert_eq!(success(waiter.await.unwrap()).0, 1);
    }
    assert_eq!(fake.mock.authenticate_call_count(), 1);
    drop(cache.authenticate(ctx(), request("t")).await);
    assert_eq!(
        fake.mock.authenticate_call_count(),
        1,
        "the load stored its result"
    );
}

#[tokio::test(start_paused = true)]
async fn fresh_bypasses_the_entry_and_an_ordinary_call_joins_it() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_authenticate(|req| {
        let subject = if req.fresh { 2 } else { 1 };
        Ok(authenticated(subject, CachePolicy::MaxAge(SECONDS(30))))
    });
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));
    drop(cache.authenticate(ctx(), request("t")).await);

    fake.hold();
    let forced = tokio::spawn({
        let cache = Arc::clone(&cache);
        async move {
            cache
                .authenticate(ctx(), request("t").with_fresh(true))
                .await
        }
    });
    settle().await;
    let ordinary = tokio::spawn({
        let cache = Arc::clone(&cache);
        async move { cache.authenticate(ctx(), request("t")).await }
    });
    settle().await;
    fake.release(1);

    assert_eq!(success(forced.await.unwrap()).0, 2);
    assert_eq!(
        success(ordinary.await.unwrap()).0,
        2,
        "joined the forced load"
    );
    let calls = fake.mock.authenticate_calls();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].fresh, "the forced load is sent fresh");
}

#[tokio::test(start_paused = true)]
async fn a_load_older_than_a_forced_one_never_stores() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_authenticate(|req| {
        let subject = if req.fresh { 2 } else { 1 };
        Ok(authenticated(subject, CachePolicy::MaxAge(SECONDS(30))))
    });
    fake.hold();
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));

    let old = tokio::spawn({
        let cache = Arc::clone(&cache);
        async move { cache.authenticate(ctx(), request("t")).await }
    });
    settle().await;
    let forced = tokio::spawn({
        let cache = Arc::clone(&cache);
        async move {
            cache
                .authenticate(ctx(), request("t").with_fresh(true))
                .await
        }
    });
    settle().await;
    // The gate is FIFO: the old load answers first, then the forced one.
    fake.release(1);
    assert_eq!(success(old.await.unwrap()).0, 1);
    // The forced load is still out: the old result must not be served.
    let between = tokio::spawn({
        let cache = Arc::clone(&cache);
        async move { cache.authenticate(ctx(), request("t")).await }
    });
    settle().await;
    fake.release(1);
    assert_eq!(success(forced.await.unwrap()).0, 2);
    assert_eq!(
        success(between.await.unwrap()).0,
        2,
        "joined the forced load"
    );

    let next = success(cache.authenticate(ctx(), request("t")).await);
    assert_eq!(
        next.0, 2,
        "the forced result is stored, the old one never was"
    );
    assert_eq!(fake.mock.authenticate_call_count(), 2);
}

#[tokio::test(start_paused = true)]
async fn only_an_exhausted_load_budget_refuses_and_a_full_store_evicts() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock
        .authenticate_returns(Ok(authenticated(1, CachePolicy::MaxAge(SECONDS(30)))));
    let cache = Arc::new(cached(
        &fake,
        &options(&json!({ "max_entries": 1, "max_in_flight": 1 })),
        time,
    ));
    drop(cache.authenticate(ctx(), request("a")).await);

    // Store full: "b" is stored and evicts "a".
    let b = success(cache.authenticate(ctx(), request("b")).await);
    drop(cache.authenticate(ctx(), request("b")).await);
    assert_eq!(b.0, 1);
    assert_eq!(fake.mock.authenticate_call_count(), 2, "b stored");
    drop(cache.authenticate(ctx(), request("a")).await);
    assert_eq!(
        fake.mock.authenticate_call_count(),
        3,
        "a was evicted, loaded again and now evicts b"
    );

    fake.hold();
    let held = tokio::spawn({
        let cache = Arc::clone(&cache);
        async move { cache.authenticate(ctx(), request("c")).await }
    });
    settle().await;
    let refused = tokio::time::timeout(SECONDS(5), cache.authenticate(ctx(), request("d")))
        .await
        .expect("refused at once, not queued");
    assert!(matches!(
        refused,
        Err(CanonicalError::ServiceUnavailable { .. })
    ));
    assert_eq!(
        fake.mock.authenticate_call_count(),
        4,
        "the refusal reached no resolver"
    );
    let hit = success(cache.authenticate(ctx(), request("a")).await);
    assert_eq!(hit.0, 1, "a stored entry is still served");
    fake.release(1);
    drop(held.await.unwrap());
}

/// At capacity the least recently used entry goes first: a hit keeps an
/// entry, an ended entry is dropped on lookup.
#[tokio::test(start_paused = true)]
async fn a_full_store_evicts_the_least_recently_used_entry() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock
        .authenticate_returns(Ok(authenticated(1, CachePolicy::MaxAge(SECONDS(30)))));
    let cache = cached(&fake, &options(&json!({ "max_entries": 2 })), time);

    drop(cache.authenticate(ctx(), request("a")).await);
    drop(cache.authenticate(ctx(), request("b")).await);
    drop(cache.authenticate(ctx(), request("a")).await); // hit: "b" is now the oldest
    drop(cache.authenticate(ctx(), request("c")).await); // evicts "b"
    assert_eq!(fake.mock.authenticate_call_count(), 3);

    drop(cache.authenticate(ctx(), request("a")).await);
    drop(cache.authenticate(ctx(), request("c")).await);
    assert_eq!(fake.mock.authenticate_call_count(), 3, "a and c are hits");
    drop(cache.authenticate(ctx(), request("b")).await);
    assert_eq!(fake.mock.authenticate_call_count(), 4, "b was evicted");

    tokio::time::advance(SECONDS(30)).await;
    drop(cache.authenticate(ctx(), request("c")).await);
    assert_eq!(
        fake.mock.authenticate_call_count(),
        5,
        "an ended entry is not served"
    );
}

#[tokio::test(start_paused = true)]
async fn a_panicking_load_fails_its_callers_and_frees_its_slot() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_authenticate(|_| panic!("backend panic"));
    let cache = cached(&fake, &options(&json!({ "max_in_flight": 1 })), time);

    let outcome = cache.authenticate(ctx(), request("t")).await;
    assert!(matches!(outcome, Err(CanonicalError::Internal { .. })));

    fake.mock
        .authenticate_returns(Ok(authenticated(1, CachePolicy::MaxAge(SECONDS(30)))));
    assert_eq!(success(cache.authenticate(ctx(), request("t")).await).0, 1);
}

/// A pre-recovery load may answer its waiters but cannot store, release
/// capacity or settle a newer load. Report recovery once.
#[traced_test]
#[tokio::test(start_paused = true)]
async fn a_load_pending_across_a_poison_recovery_is_fenced() {
    let (fake, time) = (Fake::new(), TestTime::start());
    let calls = std::sync::atomic::AtomicU64::new(0);
    fake.mock.on_authenticate(move |_| {
        let subject = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        Ok(authenticated(
            u128::from(subject),
            CachePolicy::MaxAge(SECONDS(30)),
        ))
    });
    fake.hold_plain();
    let cache = Arc::new(cached(
        &fake,
        &options(&json!({ "max_in_flight": 1 })),
        time,
    ));
    let call = |token: &'static str| {
        let cache = Arc::clone(&cache);
        tokio::spawn(
            async move { cache.authenticate(ctx(), request(token)).await }.in_current_span(),
        )
    };

    let before = call("t");
    settle().await;
    poison(&cache.inbound.shared.state);
    let after = call("t");
    settle().await;
    assert_eq!(
        fake.mock.authenticate_call_count(),
        2,
        "a new load after the reset"
    );

    fake.release(1);
    assert_eq!(
        success(within(before).await.unwrap()).0,
        1,
        "the old load answers its caller"
    );
    let joined = call("t");
    settle().await;
    assert_eq!(
        fake.mock.authenticate_call_count(),
        2,
        "joined the newer load"
    );
    let other = within(cache.authenticate(ctx(), request("u"))).await;
    assert!(
        matches!(other, Err(CanonicalError::ServiceUnavailable { .. })),
        "the old load released no capacity"
    );

    fake.release(1);
    assert_eq!(success(within(after).await.unwrap()).0, 2);
    assert_eq!(success(within(joined).await.unwrap()).0, 2);
    assert_eq!(
        success(within(cache.authenticate(ctx(), request("t"))).await).0,
        2
    );
    assert_eq!(
        fake.mock.authenticate_call_count(),
        2,
        "the newer result was stored"
    );
    logs_assert(|lines| {
        match lines
            .iter()
            .filter(|line| line.contains("recovered from a panic"))
            .count()
        {
            1 => Ok(()),
            n => Err(format!("{n} recovery events")),
        }
    });
}

/// F3-6: a caller arriving after a forced load started never joins the older
/// load, even once the forced one has finished and left no entry.
#[tokio::test(start_paused = true)]
async fn a_new_caller_never_joins_a_load_superseded_by_a_forced_one() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_authenticate(|req| {
        if req.fresh {
            Ok(AuthenticationOutcome::Rejected(Rejection::new(
                RejectionReason::Invalid,
            )))
        } else {
            Ok(authenticated(1, CachePolicy::MaxAge(SECONDS(30))))
        }
    });
    fake.hold_plain();
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));

    let old = tokio::spawn({
        let cache = Arc::clone(&cache);
        async move { cache.authenticate(ctx(), request("t")).await }
    });
    settle().await;
    let forced = cache
        .authenticate(ctx(), request("t").with_fresh(true))
        .await;
    assert!(
        matches!(forced, Ok(AuthenticationOutcome::Rejected(_))),
        "the forced load rejected"
    );
    let late = tokio::spawn({
        let cache = Arc::clone(&cache);
        async move { cache.authenticate(ctx(), request("t")).await }
    });
    settle().await;

    assert_eq!(
        fake.mock.authenticate_call_count(),
        3,
        "the late caller started its own load"
    );
    fake.release(2);
    drop(old.await.unwrap());
    drop(late.await.unwrap());
}

/// F3-9: a delivery whose credential expired on the monotonic clock is never
/// handed out, even after the wall clock was moved back.
#[tokio::test(start_paused = true)]
async fn a_delayed_delivery_past_its_expiry_is_refused_after_a_wall_rewind() {
    let time = TestTime::start();
    let clock = time.clock();
    let published = clock.now();
    let result = AuthenticationResult::new(
        identity(1).with_expires_at(time.wall_in(SECONDS(2))),
        CachePolicy::NoStore,
    );
    let expiry = super::super::expiry_at(result.security_context.expires_at, published);

    tokio::time::advance(SECONDS(3)).await;
    time.rewind(SECONDS(10));
    let outcome = super::hand_out(
        Ok(AuthenticationOutcome::Authenticated(result)),
        None,
        expiry,
        clock.now(),
    );

    assert!(
        matches!(outcome, Ok(AuthenticationOutcome::Rejected(r)) if r.reason == RejectionReason::Expired),
        "expected rejected/expired"
    );
}

/// F3-12: the public decorator itself refuses a nil identity and never
/// stores it.
#[tokio::test(start_paused = true)]
async fn the_decorator_refuses_an_unusable_identity() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock
        .authenticate_returns(Ok(AuthenticationOutcome::Authenticated(
            AuthenticationResult::new(
                crate::models::WireSecurityContext::new(
                    uuid::Uuid::nil(),
                    uuid::Uuid::from_u128(7),
                    Vec::new(),
                ),
                CachePolicy::MaxAge(SECONDS(30)),
            ),
        )));
    for options in [
        AuthNClientOptions::default(),
        options(&json!({ "max_ttl": "0s" })),
    ] {
        let cache = cached(&fake, &options, time);
        for _ in 0..2 {
            let outcome = cache.authenticate(ctx(), request("t")).await;
            assert!(
                matches!(outcome, Err(CanonicalError::Internal { .. })),
                "not refused"
            );
        }
    }
    assert_eq!(fake.mock.authenticate_call_count(), 4, "never stored");
}

/// RPC time consumes the reuse budget. A late live result reaches only its waiters.
#[tokio::test(start_paused = true)]
async fn a_slow_rpc_counts_reuse_from_its_start() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock
        .authenticate_returns(Ok(authenticated(1, CachePolicy::MaxAge(SECONDS(30)))));
    fake.hold();
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));

    let slow = tokio::spawn({
        let cache = Arc::clone(&cache);
        async move { cache.authenticate(ctx(), request("slow")).await }
    });
    settle().await;
    tokio::time::advance(SECONDS(20)).await;
    fake.release(1);
    assert_eq!(
        success(slow.await.unwrap()).1,
        CachePolicy::MaxAge(SECONDS(10))
    );

    let late = tokio::spawn({
        let cache = Arc::clone(&cache);
        async move { cache.authenticate(ctx(), request("late")).await }
    });
    settle().await;
    tokio::time::advance(SECONDS(31)).await;
    fake.release(1);
    assert_eq!(
        success(late.await.unwrap()),
        (1, CachePolicy::NoStore),
        "a live result whose budget elapsed in transit is still delivered"
    );
    fake.release(1);
    drop(cache.authenticate(ctx(), request("late")).await);
    assert_eq!(
        fake.mock.authenticate_call_count(),
        3,
        "and it was not stored"
    );
}

/// Waiters that joined before the policy was known share a `NoStore`
/// result; the next call goes to the resolver again.
#[tokio::test(start_paused = true)]
async fn no_store_is_shared_with_waiters_that_joined_before_it_was_known() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock
        .authenticate_returns(Ok(authenticated(1, CachePolicy::NoStore)));
    fake.hold();
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));

    let waiters: Vec<_> = (0..3)
        .map(|_| {
            let cache = Arc::clone(&cache);
            tokio::spawn(async move { cache.authenticate(ctx(), request("t")).await })
        })
        .collect();
    settle().await;
    fake.release(1);
    for waiter in waiters {
        assert_eq!(success(waiter.await.unwrap()), (1, CachePolicy::NoStore));
    }
    assert_eq!(fake.mock.authenticate_call_count(), 1);

    fake.release(1);
    drop(cache.authenticate(ctx(), request("t")).await);
    assert_eq!(fake.mock.authenticate_call_count(), 2);
}

/// Either clock ends reuse: a wall-clock jump forward ends it early, and a
/// rewind never extends it past the monotonic deadline.
#[tokio::test(start_paused = true)]
async fn a_wall_clock_jump_ends_reuse_and_a_rewind_never_extends_it() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock
        .authenticate_returns(Ok(authenticated(1, CachePolicy::MaxAge(SECONDS(60)))));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);

    drop(cache.authenticate(ctx(), request("jump")).await);
    tokio::time::advance(SECONDS(10)).await;
    time.jump(SECONDS(120));
    drop(cache.authenticate(ctx(), request("jump")).await);
    assert_eq!(
        fake.mock.authenticate_call_count(),
        2,
        "the wall jump ended reuse"
    );

    drop(cache.authenticate(ctx(), request("rewind")).await);
    tokio::time::advance(SECONDS(61)).await;
    time.rewind(SECONDS(300));
    drop(cache.authenticate(ctx(), request("rewind")).await);
    assert_eq!(
        fake.mock.authenticate_call_count(),
        4,
        "the rewind did not extend it"
    );
}

/// The load budget is released when a load ends: a refused token is loaded
/// once a slot is free.
#[tokio::test(start_paused = true)]
async fn the_load_budget_recovers_when_a_load_ends() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock
        .authenticate_returns(Ok(authenticated(1, CachePolicy::MaxAge(SECONDS(30)))));
    fake.hold();
    let cache = Arc::new(cached(
        &fake,
        &options(&json!({ "max_in_flight": 1 })),
        time,
    ));

    let held = tokio::spawn({
        let cache = Arc::clone(&cache);
        async move { cache.authenticate(ctx(), request("a")).await }
    });
    settle().await;
    let refused = cache.authenticate(ctx(), request("b")).await;
    assert!(matches!(
        refused,
        Err(CanonicalError::ServiceUnavailable { .. })
    ));
    fake.release(1);
    drop(held.await.unwrap());

    fake.release(1);
    assert_eq!(success(cache.authenticate(ctx(), request("b")).await).0, 1);
    assert_eq!(fake.mock.authenticate_call_count(), 2);
}

/// C-3: a clock rollback during a 3s RPC cannot save a credential with
/// 2s left at RPC start, even with caching disabled.
#[tokio::test(start_paused = true)]
async fn a_wall_rewind_during_the_call_does_not_revive_an_expired_result() {
    for max_ttl in ["300s", "0s"] {
        let (fake, time) = (Fake::new(), TestTime::start());
        fake.mock
            .authenticate_returns(Ok(AuthenticationOutcome::Authenticated(
                AuthenticationResult::new(
                    identity(1).with_expires_at(time.wall_in(SECONDS(2))),
                    CachePolicy::MaxAge(SECONDS(60)),
                ),
            )));
        fake.hold();
        let cache = Arc::new(cached(
            &fake,
            &options(&json!({ "max_ttl": max_ttl })),
            time,
        ));
        let call = {
            let cache = Arc::clone(&cache);
            tokio::spawn(async move { cache.authenticate(ctx(), request("t")).await })
        };
        settle().await;
        tokio::time::advance(SECONDS(3)).await;
        time.rewind(SECONDS(10));
        fake.release(1);

        assert!(
            matches!(call.await.unwrap(), Ok(AuthenticationOutcome::Rejected(r)) if r.reason == RejectionReason::Expired),
            "max_ttl {max_ttl}: expected rejected/expired"
        );
    }
}
