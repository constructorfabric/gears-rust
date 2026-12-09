#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::json;
use toolkit_canonical_errors::CanonicalError;

use super::super::CachedAuthNResolver;
use super::super::fake::{Fake, TestTime, cached, cached_with_jitter, ctx, identity, settle};
use crate::contract::AuthNResolverApi;
use crate::error::{Rejection, RejectionReason};
use crate::models::{
    CachePolicy, ClientCredentialsOutcome, ClientCredentialsRequest, ClientCredentialsResult,
};
use crate::options::AuthNClientOptions;
use crate::scopes::ScopeSet;

const SECONDS: fn(u64) -> Duration = Duration::from_secs;

type Outcome = Result<ClientCredentialsOutcome, CanonicalError>;

fn options(value: &serde_json::Value) -> AuthNClientOptions {
    serde_json::from_value(json!({ "cache": { "s2s": value } })).expect("options")
}

fn request() -> ClientCredentialsRequest {
    ClientCredentialsRequest::new("svc", "secret")
}

/// `Issued` with token `tok-{n}`, reusable for `max_age`.
fn issued(n: usize, max_age: Duration) -> ClientCredentialsOutcome {
    ClientCredentialsOutcome::Issued(
        ClientCredentialsResult::new(identity(1), CachePolicy::MaxAge(max_age))
            .with_access_token(format!("tok-{n}")),
    )
}

/// A resolver issuing `tok-1`, `tok-2`, … for `max_age` each.
fn issuing(fake: &Fake, max_age: Duration) {
    let next = AtomicUsize::new(0);
    fake.mock
        .on_exchange(move |_| Ok(issued(next.fetch_add(1, Ordering::SeqCst) + 1, max_age)));
}

/// The number of the issued token; panics with a fixed text otherwise.
fn token(outcome: Outcome) -> usize {
    match outcome {
        Ok(ClientCredentialsOutcome::Issued(result)) => result
            .access_token
            .as_ref()
            .and_then(|token| token.expose_secret().strip_prefix("tok-")?.parse().ok())
            .expect("a test token"),
        _ => panic!("expected an issued outcome"),
    }
}

fn policy(outcome: &Outcome) -> CachePolicy {
    match outcome {
        Ok(ClientCredentialsOutcome::Issued(result)) => result.cache,
        _ => panic!("expected an issued outcome"),
    }
}

fn unavailable(outcome: &Outcome) -> bool {
    matches!(outcome, Err(CanonicalError::ServiceUnavailable { .. }))
}

async fn spawn_exchange(
    cache: &Arc<CachedAuthNResolver>,
    req: ClientCredentialsRequest,
) -> tokio::task::JoinHandle<Outcome> {
    let cache = Arc::clone(cache);
    let handle = tokio::spawn(async move { cache.exchange_client_credentials(ctx(), req).await });
    settle().await;
    handle
}

/// What the resolver was sent: `(fresh, the rejected token's number)`.
fn sent(fake: &Fake) -> Vec<(bool, Option<usize>)> {
    fake.mock
        .exchange_calls()
        .iter()
        .map(|req| {
            let rejected = req
                .rejected_access_token
                .as_ref()
                .and_then(|token| token.expose_secret().strip_prefix("tok-")?.parse().ok());
            (req.fresh, rejected)
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn reuse_ends_a_safety_margin_before_max_age_and_answers_the_remainder() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);

    let first = cache.exchange_client_credentials(ctx(), request()).await;
    tokio::time::advance(SECONDS(100)).await;
    let second = cache.exchange_client_credentials(ctx(), request()).await;

    assert_eq!(
        policy(&first),
        CachePolicy::MaxAge(SECONDS(270)),
        "300s - 30s margin"
    );
    assert_eq!(policy(&second), CachePolicy::MaxAge(SECONDS(170)));
    assert!(token(second) == 1, "the credential is the expected one");
    assert_eq!(fake.mock.exchange_call_count(), 1);
}

#[tokio::test(start_paused = true)]
async fn expires_at_and_max_ttl_bound_reuse_and_a_short_lifetime_is_not_stored() {
    let (fake, time) = (Fake::new(), TestTime::start());
    let expires_at = time.wall_in(SECONDS(100));
    fake.mock.on_exchange(move |_| {
        Ok(ClientCredentialsOutcome::Issued(
            ClientCredentialsResult::new(
                identity(1).with_expires_at(expires_at),
                CachePolicy::MaxAge(SECONDS(600)),
            )
            .with_access_token("tok-1"),
        ))
    });
    let cache = cached(&fake, &options(&json!({ "max_ttl": "5m" })), time);
    let first = cache.exchange_client_credentials(ctx(), request()).await;
    assert_eq!(
        policy(&first),
        CachePolicy::MaxAge(SECONDS(70)),
        "expires_at - margin"
    );

    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(600));
    let cache = cached(&fake, &options(&json!({ "max_ttl": "2m" })), time);
    let first = cache.exchange_client_credentials(ctx(), request()).await;
    assert_eq!(
        policy(&first),
        CachePolicy::MaxAge(SECONDS(90)),
        "max_ttl - margin"
    );

    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(20));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    let first = cache.exchange_client_credentials(ctx(), request()).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    assert_eq!(
        policy(&first),
        CachePolicy::NoStore,
        "shorter than the margin"
    );
    assert_eq!(fake.mock.exchange_call_count(), 2);
}

#[tokio::test(start_paused = true)]
async fn the_secret_and_the_scopes_are_part_of_the_key() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    let scoped = ScopeSet::new(["read"]).expect("scopes");

    let a = cache.exchange_client_credentials(ctx(), request()).await;
    let b = cache
        .exchange_client_credentials(ctx(), ClientCredentialsRequest::new("svc", "other"))
        .await;
    let c = cache
        .exchange_client_credentials(ctx(), request().with_scopes(Some(scoped)))
        .await;
    let a_again = cache.exchange_client_credentials(ctx(), request()).await;

    assert!(
        [token(a), token(b), token(c), token(a_again)] == [1, 2, 3, 1],
        "the credential is the expected one"
    );
}

#[tokio::test(start_paused = true)]
async fn a_call_past_the_refresh_point_refreshes_in_the_background_with_a_plain_call() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));
    drop(cache.exchange_client_credentials(ctx(), request()).await);

    // Lifetime 300s, jitter 0.5: the refresh point is at 75% = 225s.
    tokio::time::advance(SECONDS(220)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    assert_eq!(fake.mock.exchange_call_count(), 1, "not yet");

    tokio::time::advance(SECONDS(10)).await;
    fake.hold();
    let during = cache.exchange_client_credentials(ctx(), request()).await;
    settle().await;
    let still = cache.exchange_client_credentials(ctx(), request()).await;
    assert!(
        (token(during), token(still)) == (1, 1),
        "the entry serves meanwhile"
    );
    assert_eq!(fake.mock.exchange_call_count(), 2, "one background load");

    fake.release(1);
    settle().await;
    let after = cache.exchange_client_credentials(ctx(), request()).await;
    assert!(token(after) == 2, "the credential is the expected one");
    assert_eq!(
        sent(&fake),
        vec![(false, None), (false, None)],
        "background is plain"
    );
}

#[tokio::test(start_paused = true)]
async fn fresh_closes_the_entry_and_joins_only_a_forced_load() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));
    drop(cache.exchange_client_credentials(ctx(), request()).await);

    fake.hold();
    let forced = spawn_exchange(&cache, request().with_fresh(true)).await;
    let ordinary = spawn_exchange(&cache, request()).await;
    let forced_too = spawn_exchange(&cache, request().with_fresh(true)).await;
    fake.release(1);

    assert!(
        token(forced.await.unwrap()) == 2,
        "the credential is the expected one"
    );
    assert!(token(ordinary.await.unwrap()) == 2, "the entry was closed");
    assert!(
        token(forced_too.await.unwrap()) == 2,
        "coalesced with the forced load"
    );
    assert_eq!(sent(&fake), vec![(false, None), (true, None)]);
}

#[tokio::test(start_paused = true)]
async fn compare_and_refresh_returns_a_different_stored_token_without_a_load() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);

    let other = cache
        .exchange_client_credentials(ctx(), request().after_rejection("tok-0"))
        .await;
    assert!(token(other) == 1, "the credential is the expected one");
    assert_eq!(fake.mock.exchange_call_count(), 1);

    let replaced = cache
        .exchange_client_credentials(ctx(), request().after_rejection("tok-1"))
        .await;
    let next = cache.exchange_client_credentials(ctx(), request()).await;
    assert!(
        (token(replaced), token(next)) == (2, 2),
        "the credential is the expected one"
    );
    assert_eq!(sent(&fake), vec![(false, None), (true, Some(1))]);
}

#[tokio::test(start_paused = true)]
async fn a_conditional_caller_joins_a_plain_load_and_issues_when_it_returns_the_rejected_token() {
    let (fake, time) = (Fake::new(), TestTime::start());
    // The first (plain) load answers tok-1 from the plugin cache; a load
    // after a rejection issues tok-2.
    fake.mock.on_exchange(|req| {
        let n = if req.rejected_access_token.is_some() {
            2
        } else {
            1
        };
        Ok(issued(n, SECONDS(300)))
    });
    fake.hold();
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));

    let plain = spawn_exchange(&cache, request()).await;
    let conditional = spawn_exchange(&cache, request().after_rejection("tok-1")).await;
    assert_eq!(fake.mock.exchange_call_count(), 1, "joined the plain load");
    fake.release(2);

    assert!(
        token(plain.await.unwrap()) == 1,
        "the credential is the expected one"
    );
    assert!(
        token(conditional.await.unwrap()) == 2,
        "the same token is no answer"
    );
    assert_eq!(sent(&fake), vec![(false, None), (true, Some(1))]);
}

#[tokio::test(start_paused = true)]
async fn a_plain_fresh_caller_never_joins_a_conditional_load() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    fake.hold();
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));

    let conditional = spawn_exchange(&cache, request().after_rejection("tok-0")).await;
    let forced = spawn_exchange(&cache, request().with_fresh(true)).await;
    fake.release(2);

    let (a, b) = (
        token(conditional.await.unwrap()),
        token(forced.await.unwrap()),
    );
    assert_ne!(a, b);
    assert_eq!(fake.mock.exchange_call_count(), 2);
}

#[tokio::test(start_paused = true)]
async fn an_error_backs_off_even_fresh_calls_and_answers_retry_after() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock
        .exchange_returns(Err(CanonicalError::service_unavailable().create()));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);

    let first = cache.exchange_client_credentials(ctx(), request()).await;
    let plain = cache.exchange_client_credentials(ctx(), request()).await;
    let fresh = cache
        .exchange_client_credentials(ctx(), request().with_fresh(true))
        .await;
    assert!(unavailable(&first) && unavailable(&plain) && unavailable(&fresh));
    assert!(
        plain
            .unwrap_err()
            .retry_after_seconds()
            .is_some_and(|s| s >= 1)
    );
    assert_eq!(
        fake.mock.exchange_call_count(),
        1,
        "nothing reached the resolver"
    );

    // First backoff: 1s * (0.5 + 0.5 * 0.5), never below min_backoff = 1s.
    tokio::time::advance(Duration::from_millis(900)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    assert_eq!(fake.mock.exchange_call_count(), 1, "at least min_backoff");
    tokio::time::advance(Duration::from_millis(200)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    assert_eq!(fake.mock.exchange_call_count(), 2);
    // Second backoff: 2s * 0.75 = 1.5s.
    tokio::time::advance(SECONDS(1)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    assert_eq!(fake.mock.exchange_call_count(), 2, "the backoff grew");
    tokio::time::advance(Duration::from_millis(600)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    assert_eq!(fake.mock.exchange_call_count(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_rejection_is_repeated_for_the_window_and_drops_the_entry() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);

    fake.mock
        .exchange_returns(Ok(ClientCredentialsOutcome::Rejected(Rejection::new(
            RejectionReason::InvalidClient,
        ))));
    let forced = cache
        .exchange_client_credentials(ctx(), request().with_fresh(true))
        .await;
    let plain = cache.exchange_client_credentials(ctx(), request()).await;

    for outcome in [forced, plain] {
        assert!(
            matches!(outcome, Ok(ClientCredentialsOutcome::Rejected(r)) if r.reason == RejectionReason::InvalidClient),
            "expected rejected/invalid_client"
        );
    }
    assert_eq!(fake.mock.exchange_call_count(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_failed_background_refresh_keeps_serving_a_live_entry_only_after_an_outage() {
    for (error, serves) in [
        (CanonicalError::service_unavailable().create(), true),
        (CanonicalError::internal("boom").create(), false),
    ] {
        let (fake, time) = (Fake::new(), TestTime::start());
        issuing(&fake, SECONDS(330));
        let cache = cached(&fake, &AuthNClientOptions::default(), time);
        drop(cache.exchange_client_credentials(ctx(), request()).await);

        fake.mock.exchange_returns(Err(error));
        tokio::time::advance(SECONDS(230)).await;
        drop(cache.exchange_client_credentials(ctx(), request()).await);
        settle().await;
        let after = cache.exchange_client_credentials(ctx(), request()).await;

        assert_eq!(fake.mock.exchange_call_count(), 2);
        if serves {
            assert!(token(after) == 1, "the live entry serves");
        } else {
            assert!(unavailable(&after), "an internal failure drops the entry");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_full_cache_refuses_a_new_key_without_a_load() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    let cache = cached(&fake, &options(&json!({ "max_entries": 1 })), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);

    let refused = cache
        .exchange_client_credentials(ctx(), ClientCredentialsRequest::new("other", "secret"))
        .await;
    assert!(unavailable(&refused));
    assert_eq!(fake.mock.exchange_call_count(), 1);

    tokio::time::advance(SECONDS(300)).await;
    let admitted = cache
        .exchange_client_credentials(ctx(), ClientCredentialsRequest::new("other", "secret"))
        .await;
    assert!(token(admitted) == 2, "an expired key frees its place");
}

#[tokio::test(start_paused = true)]
async fn a_load_past_the_acquisition_timeout_is_unavailable() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    fake.hold();
    let cache = cached(
        &fake,
        &options(&json!({ "acquisition_timeout": "2s" })),
        time,
    );

    let started = tokio::time::Instant::now();
    let outcome = cache.exchange_client_credentials(ctx(), request()).await;
    assert!(unavailable(&outcome));
    assert_eq!(
        started.elapsed(),
        SECONDS(2),
        "bounded by acquisition_timeout"
    );
}

#[tokio::test(start_paused = true)]
async fn an_expired_token_counts_as_a_failed_load() {
    let (fake, time) = (Fake::new(), TestTime::start());
    let expired = time.wall_ago(SECONDS(1));
    fake.mock.on_exchange(move |_| {
        Ok(ClientCredentialsOutcome::Issued(
            ClientCredentialsResult::new(
                identity(1).with_expires_at(expired),
                CachePolicy::MaxAge(SECONDS(300)),
            )
            .with_access_token("tok-1"),
        ))
    });
    let cache = cached(&fake, &AuthNClientOptions::default(), time);

    let first = cache.exchange_client_credentials(ctx(), request()).await;
    let second = cache.exchange_client_credentials(ctx(), request()).await;
    assert!(unavailable(&first) && unavailable(&second));
    assert_eq!(fake.mock.exchange_call_count(), 1, "backed off");
}

#[tokio::test(start_paused = true)]
async fn a_late_older_load_does_not_resurrect_a_closed_entry() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    fake.hold();
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));

    let old = spawn_exchange(&cache, request()).await;
    let forced = spawn_exchange(&cache, request().with_fresh(true)).await;
    fake.release(1);
    assert!(
        token(old.await.unwrap()) == 1,
        "the credential is the expected one"
    );
    let between = spawn_exchange(&cache, request()).await;
    fake.release(1);

    assert!(
        token(forced.await.unwrap()) == 2,
        "the credential is the expected one"
    );
    assert!(
        token(between.await.unwrap()) == 2,
        "never served the older token"
    );
    assert!(
        token(cache.exchange_client_credentials(ctx(), request()).await) == 2,
        "the credential is the expected one"
    );
}

#[tokio::test(start_paused = true)]
async fn a_zero_max_ttl_passes_every_call_through() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    let cache = cached(&fake, &options(&json!({ "max_ttl": "0s" })), time);

    let first = cache.exchange_client_credentials(ctx(), request()).await;
    let second = cache.exchange_client_credentials(ctx(), request()).await;

    assert_eq!(policy(&first), CachePolicy::NoStore);
    assert!(token(second) == 2, "the credential is the expected one");
}

/// F3-6: a caller arriving while an older plain load and a forced load run
/// joins the forced one.
#[tokio::test(start_paused = true)]
async fn a_new_caller_never_joins_a_load_superseded_by_a_forced_one() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    fake.hold();
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));

    let old = spawn_exchange(&cache, request()).await;
    let forced = spawn_exchange(&cache, request().with_fresh(true)).await;
    let late = spawn_exchange(&cache, request()).await;
    fake.release(2);

    assert!(
        token(old.await.unwrap()) == 1,
        "the credential is the expected one"
    );
    assert!(
        token(forced.await.unwrap()) == 2,
        "the credential is the expected one"
    );
    assert!(token(late.await.unwrap()) == 2, "joined the forced load");
}

/// F3-7: a conditional caller that joined a plain load issues itself unless
/// the plain load returned an eligible replacement.
#[tokio::test(start_paused = true)]
async fn a_conditional_caller_needs_an_eligible_replacement_from_a_plain_load() {
    let ineligible: [ClientCredentialsResult; 2] = [
        // A distinct token, not reusable.
        ClientCredentialsResult::new(identity(1), CachePolicy::NoStore).with_access_token("tok-1"),
        // No token at all.
        ClientCredentialsResult::new(identity(1), CachePolicy::MaxAge(SECONDS(300))),
    ];
    for plain in ineligible {
        let (fake, time) = (Fake::new(), TestTime::start());
        fake.mock.on_exchange(move |req| {
            if req.rejected_access_token.is_some() {
                Ok(issued(9, SECONDS(300)))
            } else {
                Ok(ClientCredentialsOutcome::Issued(plain.clone()))
            }
        });
        fake.hold();
        let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));

        let ordinary = spawn_exchange(&cache, request()).await;
        let conditional = spawn_exchange(&cache, request().after_rejection("tok-0")).await;
        fake.release(2);

        assert!(
            ordinary.await.unwrap().is_ok(),
            "the ordinary caller keeps its delivery"
        );
        assert!(
            token(conditional.await.unwrap()) == 9,
            "the credential is the expected one"
        );
        assert_eq!(sent(&fake), vec![(false, None), (true, Some(0))]);
    }
}

/// F3-8: during backoff a conditional caller gets the last outcome, not the
/// fallback entry; an ordinary caller still gets the entry. No RPC either way.
#[tokio::test(start_paused = true)]
async fn backoff_wins_over_the_conditional_shortcut() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    fake.mock
        .exchange_returns(Err(CanonicalError::service_unavailable().create()));
    tokio::time::advance(SECONDS(230)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    settle().await;
    assert_eq!(fake.mock.exchange_call_count(), 2, "the refresh failed");

    let conditional = cache
        .exchange_client_credentials(ctx(), request().after_rejection("tok-0"))
        .await;
    let ordinary = cache.exchange_client_credentials(ctx(), request()).await;

    assert!(
        unavailable(&conditional),
        "backoff answers the conditional caller"
    );
    assert!(
        token(ordinary) == 1,
        "the fallback entry serves ordinary callers"
    );
    assert_eq!(fake.mock.exchange_call_count(), 2);
}

/// F3-9: a waiter's expired delivery counts once as a failed load of the
/// current generation, and an older one cannot erase a newer success.
#[tokio::test(start_paused = true)]
async fn an_expired_delivery_backs_off_only_its_own_generation() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    let s2s = &cache.s2s;
    let key = super::Key {
        client_id: "svc".to_owned(),
        secret: s2s.mac.as_ref().unwrap().sign(b"secret").unwrap(),
        scopes: None,
    };
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    let first = s2s.shared.lock().slots[&key].settled;
    tokio::time::advance(SECONDS(300)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);

    s2s.fail_delivery(&key, first);
    assert!(
        token(cache.exchange_client_credentials(ctx(), request()).await) == 2,
        "older: ignored"
    );

    let second = s2s.shared.lock().slots[&key].settled;
    s2s.fail_delivery(&key, second);
    s2s.fail_delivery(&key, second);
    assert!(unavailable(
        &cache.exchange_client_credentials(ctx(), request()).await
    ));
    assert_eq!(fake.mock.exchange_call_count(), 2, "backed off, no new RPC");
    assert_eq!(s2s.shared.lock().slots[&key].failures, 1, "counted once");
}

/// F3-10: with `max_ttl = 0` a conditional call is still sent fresh, with its token.
#[tokio::test(start_paused = true)]
async fn the_bypass_keeps_conditional_semantics() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    let cache = cached(&fake, &options(&json!({ "max_ttl": "0s" })), time);

    drop(
        cache
            .exchange_client_credentials(ctx(), request().after_rejection("tok-0"))
            .await,
    );

    assert_eq!(sent(&fake), vec![(true, Some(0))]);
}

/// F3-11: the backoff grows up to `max_backoff`, whatever `min_backoff` is.
#[tokio::test(start_paused = true)]
async fn backoff_reaches_max_backoff() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock
        .exchange_returns(Err(CanonicalError::service_unavailable().create()));
    let cache = cached(
        &fake,
        &options(&json!({ "min_backoff": "1us", "max_backoff": "60s" })),
        time,
    );
    for _ in 0..27 {
        drop(cache.exchange_client_credentials(ctx(), request()).await);
        tokio::time::advance(SECONDS(61)).await;
    }
    drop(cache.exchange_client_credentials(ctx(), request()).await);

    let retry = cache.exchange_client_credentials(ctx(), request()).await;
    let seconds = retry
        .unwrap_err()
        .retry_after_seconds()
        .expect("retry_after");
    assert!((30..=60).contains(&seconds), "retry_after {seconds}s");
}

/// F3-12: the public decorator itself refuses a nil identity.
#[tokio::test(start_paused = true)]
async fn the_decorator_refuses_an_unusable_identity() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock
        .exchange_returns(Ok(ClientCredentialsOutcome::Issued(
            ClientCredentialsResult::new(
                crate::models::WireSecurityContext::new(
                    uuid::Uuid::from_u128(7),
                    uuid::Uuid::nil(),
                    Vec::new(),
                ),
                CachePolicy::MaxAge(SECONDS(300)),
            )
            .with_access_token("tok-1"),
        )));
    for options in [
        AuthNClientOptions::default(),
        options(&json!({ "max_ttl": "0s" })),
    ] {
        let cache = cached(&fake, &options, time);
        let outcome = cache.exchange_client_credentials(ctx(), request()).await;
        assert!(
            matches!(outcome, Err(CanonicalError::Internal { .. })),
            "not refused"
        );
    }
}

/// F3-13: the S2S budget counts every running load: a key with an ordinary
/// and a forced load in flight fills `max_entries = 2`.
#[tokio::test(start_paused = true)]
async fn the_s2s_budget_counts_every_running_load() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    fake.hold();
    let cache = Arc::new(cached(&fake, &options(&json!({ "max_entries": 2 })), time));

    let ordinary = spawn_exchange(&cache, request()).await;
    let forced = spawn_exchange(&cache, request().with_fresh(true)).await;
    let refused = cache
        .exchange_client_credentials(ctx(), ClientCredentialsRequest::new("other", "secret"))
        .await;

    assert!(unavailable(&refused));
    assert_eq!(fake.mock.exchange_call_count(), 2);
    fake.release(2);
    drop(ordinary.await.unwrap());
    drop(forced.await.unwrap());
}

/// F3-6: once a forced load settled without leaving an entry (`NoStore`), a
/// late caller starts its own load instead of joining the older plain one.
#[tokio::test(start_paused = true)]
async fn a_late_caller_never_joins_a_plain_load_older_than_a_settled_forced_one() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_exchange(|req| {
        if req.fresh {
            Ok(ClientCredentialsOutcome::Issued(
                ClientCredentialsResult::new(identity(1), CachePolicy::NoStore)
                    .with_access_token("tok-2"),
            ))
        } else {
            Ok(issued(1, SECONDS(300)))
        }
    });
    fake.hold_plain();
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));

    let old = spawn_exchange(&cache, request()).await;
    let forced = cache
        .exchange_client_credentials(ctx(), request().with_fresh(true))
        .await;
    assert!(token(forced) == 2, "the credential is the expected one");
    let late = spawn_exchange(&cache, request()).await;

    assert_eq!(
        fake.mock.exchange_call_count(),
        3,
        "the late caller loads itself"
    );
    fake.release(2);
    drop(old.await.unwrap());
    drop(late.await.unwrap());
}

fn no_store(n: usize) -> ClientCredentialsOutcome {
    ClientCredentialsOutcome::Issued(
        ClientCredentialsResult::new(identity(1), CachePolicy::NoStore)
            .with_access_token(format!("tok-{n}")),
    )
}

/// F3-9 (reopened): admitting an unrelated key does not forget the
/// generation a delayed waiter needs to record its expired delivery.
#[tokio::test(start_paused = true)]
async fn an_unrelated_admission_keeps_the_generation_of_an_idle_key() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.exchange_returns(Ok(no_store(1)));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    let s2s = &cache.s2s;
    let key = super::Key {
        client_id: "svc".to_owned(),
        secret: s2s.mac.as_ref().unwrap().sign(b"secret").unwrap(),
        scopes: None,
    };
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    let published = s2s.shared.lock().slots[&key].settled;
    drop(
        cache
            .exchange_client_credentials(ctx(), ClientCredentialsRequest::new("other", "secret"))
            .await,
    );

    s2s.fail_delivery(&key, published);
    let next = cache.exchange_client_credentials(ctx(), request()).await;

    assert!(unavailable(&next), "backed off");
    assert_eq!(fake.mock.exchange_call_count(), 2, "no new RPC for the key");
}

/// F3-11 (reopened): an unrelated admission keeps a key's failure history.
#[tokio::test(start_paused = true)]
async fn an_unrelated_admission_keeps_the_failure_history() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_exchange(|req| {
        if req.client_id == "svc" {
            Err(CanonicalError::service_unavailable().create())
        } else {
            Ok(issued(1, SECONDS(300)))
        }
    });
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    tokio::time::advance(Duration::from_millis(1100)).await;
    drop(
        cache
            .exchange_client_credentials(ctx(), ClientCredentialsRequest::new("other", "secret"))
            .await,
    );
    drop(cache.exchange_client_credentials(ctx(), request()).await);

    let retry = cache.exchange_client_credentials(ctx(), request()).await;
    // Second failure: 2s * 0.75 = 1.5s, rounded up.
    assert_eq!(retry.unwrap_err().retry_after_seconds(), Some(2));
}

/// F3-11 (reopened): the growth reaches `max_backoff` even from a
/// one-nanosecond `min_backoff`.
#[tokio::test(start_paused = true)]
async fn backoff_reaches_max_backoff_from_a_nanosecond() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock
        .exchange_returns(Err(CanonicalError::service_unavailable().create()));
    let cache = cached(
        &fake,
        &options(&json!({ "min_backoff": "1ns", "max_backoff": "60s" })),
        time,
    );
    for _ in 0..39 {
        drop(cache.exchange_client_credentials(ctx(), request()).await);
        tokio::time::advance(SECONDS(61)).await;
    }
    drop(cache.exchange_client_credentials(ctx(), request()).await);

    let retry = cache.exchange_client_credentials(ctx(), request()).await;
    let seconds = retry
        .unwrap_err()
        .retry_after_seconds()
        .expect("retry_after");
    assert!((30..=60).contains(&seconds), "retry_after {seconds}s");
}

/// F3-13 (reopened): a second load on the same key needs a unit too.
#[tokio::test(start_paused = true)]
async fn a_second_load_on_a_key_needs_its_own_unit() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    fake.hold();
    let cache = Arc::new(cached(&fake, &options(&json!({ "max_entries": 1 })), time));

    let ordinary = spawn_exchange(&cache, request()).await;
    let forced = cache
        .exchange_client_credentials(ctx(), request().with_fresh(true))
        .await;

    assert!(unavailable(&forced));
    assert_eq!(fake.mock.exchange_call_count(), 1);
    fake.release(1);
    drop(ordinary.await.unwrap());
}

/// F3-13 (reopened): a live entry and its background refresh fill two units;
/// a key readmitted from an empty slot is refused, and a refresh that does
/// not fit is skipped while the entry serves.
#[tokio::test(start_paused = true)]
async fn the_budget_covers_background_and_readmitted_keys() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_exchange(|req| {
        if req.client_id == "nostore" {
            Ok(no_store(7))
        } else {
            Ok(issued(1, SECONDS(330)))
        }
    });
    let cache = Arc::new(cached(&fake, &options(&json!({ "max_entries": 2 })), time));
    let other = || ClientCredentialsRequest::new("nostore", "secret");
    drop(cache.exchange_client_credentials(ctx(), other()).await);
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    tokio::time::advance(SECONDS(230)).await;
    fake.hold();
    assert!(
        token(cache.exchange_client_credentials(ctx(), request()).await) == 1,
        "the credential is the expected one"
    );
    settle().await;
    assert_eq!(
        fake.mock.exchange_call_count(),
        3,
        "the background refresh runs"
    );

    let refused = cache.exchange_client_credentials(ctx(), other()).await;
    assert!(unavailable(&refused));
    assert_eq!(fake.mock.exchange_call_count(), 3);
    fake.release(1);
    settle().await;

    // One unit: the entry alone fills it, so its refresh waits.
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = cached(&fake, &options(&json!({ "max_entries": 1 })), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    tokio::time::advance(SECONDS(230)).await;
    assert!(
        token(cache.exchange_client_credentials(ctx(), request()).await) == 1,
        "the credential is the expected one"
    );
    settle().await;
    assert_eq!(
        fake.mock.exchange_call_count(),
        1,
        "no room for the refresh"
    );
}

fn used_units(cache: &CachedAuthNResolver) -> usize {
    let now = cache.s2s.shared.clock.now();
    cache
        .s2s
        .shared
        .lock()
        .slots
        .values()
        .map(|slot| slot.units(now))
        .sum()
}

/// One failure is shared by every waiter of the load.
#[tokio::test(start_paused = true)]
async fn one_failure_is_shared_by_all_waiters() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock
        .exchange_returns(Err(CanonicalError::service_unavailable().create()));
    fake.hold();
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));

    let mut waiters = Vec::new();
    for _ in 0..3 {
        waiters.push(spawn_exchange(&cache, request()).await);
    }
    fake.release(1);
    for waiter in waiters {
        assert!(unavailable(&waiter.await.unwrap()));
    }
    assert_eq!(fake.mock.exchange_call_count(), 1);
}

/// A success resets the backoff: the next failure waits `min_backoff` again.
#[tokio::test(start_paused = true)]
async fn a_success_resets_the_backoff() {
    let (fake, time) = (Fake::new(), TestTime::start());
    let fail = || Err(CanonicalError::service_unavailable().create());
    fake.mock.exchange_returns(fail());
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    tokio::time::advance(Duration::from_millis(1100)).await;
    fake.mock.exchange_returns(Ok(no_store(1)));
    assert!(
        token(cache.exchange_client_credentials(ctx(), request()).await) == 1,
        "the credential is the expected one"
    );

    fake.mock.exchange_returns(fail());
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    tokio::time::advance(Duration::from_millis(1100)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);

    assert_eq!(
        fake.mock.exchange_call_count(),
        4,
        "back to min_backoff, not 1.5s"
    );
}

/// Jitter keeps the backoff within [delay / 2, delay] and the refresh point
/// within 70-80% of the stored lifetime.
#[tokio::test(start_paused = true)]
async fn jitter_bounds_the_backoff_and_the_refresh_point() {
    for (jitter, retry_after) in [(0.0, 1), (0.999, 2)] {
        let (fake, time) = (Fake::new(), TestTime::start());
        fake.mock
            .exchange_returns(Err(CanonicalError::service_unavailable().create()));
        let cache = cached_with_jitter(&fake, &AuthNClientOptions::default(), time, jitter);
        drop(cache.exchange_client_credentials(ctx(), request()).await);
        tokio::time::advance(SECONDS(5)).await;
        drop(cache.exchange_client_credentials(ctx(), request()).await);
        // Second failure: 2s * (0.5 + 0.5 * jitter).
        let retry = cache.exchange_client_credentials(ctx(), request()).await;
        assert_eq!(retry.unwrap_err().retry_after_seconds(), Some(retry_after));
    }
    // Lifetime 300s: the refresh point is at 210s (jitter 0) .. 240s (jitter 1).
    for (jitter, quiet, refreshes) in [(0.0, 209, 211), (0.999, 239, 241)] {
        let (fake, time) = (Fake::new(), TestTime::start());
        issuing(&fake, SECONDS(330));
        let cache = cached_with_jitter(&fake, &AuthNClientOptions::default(), time, jitter);
        drop(cache.exchange_client_credentials(ctx(), request()).await);
        tokio::time::advance(SECONDS(quiet)).await;
        drop(cache.exchange_client_credentials(ctx(), request()).await);
        settle().await;
        assert_eq!(
            fake.mock.exchange_call_count(),
            1,
            "jitter {jitter}: not yet"
        );
        tokio::time::advance(SECONDS(refreshes - quiet)).await;
        drop(cache.exchange_client_credentials(ctx(), request()).await);
        settle().await;
        assert_eq!(
            fake.mock.exchange_call_count(),
            2,
            "jitter {jitter}: refreshed"
        );
    }
}

/// A background result with the same bearer is stored and rescheduled from
/// its remaining lifetime: no immediate second call, no automatic `fresh`.
#[tokio::test(start_paused = true)]
async fn a_same_bearer_background_result_is_rescheduled_from_its_remaining_lifetime() {
    let (fake, time) = (Fake::new(), TestTime::start());
    let calls = AtomicUsize::new(0);
    // The plugin answers the same token, with what is left of its lifetime.
    fake.mock.on_exchange(move |_| {
        let max_age = if calls.fetch_add(1, Ordering::SeqCst) == 0 {
            330
        } else {
            99
        };
        Ok(issued(1, SECONDS(max_age)))
    });
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    tokio::time::advance(SECONDS(230)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    settle().await;
    assert_eq!(fake.mock.exchange_call_count(), 2, "one background refresh");

    // Stored lifetime 99s - 30s = 69s: the next point is at 75% = 51.75s.
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    tokio::time::advance(SECONDS(51)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    settle().await;
    assert_eq!(
        fake.mock.exchange_call_count(),
        2,
        "no immediate second call"
    );
    tokio::time::advance(SECONDS(1)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    settle().await;
    assert_eq!(fake.mock.exchange_call_count(), 3);
    assert!(sent(&fake).iter().all(|(fresh, _)| !fresh), "never fresh");
}

/// A forced call during a background load does not join it, and the late
/// background completion never replaces the forced result.
#[tokio::test(start_paused = true)]
async fn a_forced_call_during_a_background_load_wins_over_its_late_completion() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    tokio::time::advance(SECONDS(230)).await;
    fake.hold_plain();
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    settle().await;

    let forced = cache
        .exchange_client_credentials(ctx(), request().with_fresh(true))
        .await;
    assert!(token(forced) == 3, "its own load");
    fake.release(1);
    settle().await;

    assert!(
        token(cache.exchange_client_credentials(ctx(), request()).await) == 3,
        "the credential is the expected one"
    );
    assert_eq!(
        sent(&fake),
        vec![(false, None), (false, None), (true, None)]
    );
}

/// Conditional callers with different rejected tokens: B never gets its own
/// rejected token back without an issuance attempt.
#[tokio::test(start_paused = true)]
async fn conditional_callers_with_different_rejected_tokens() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_exchange(|req| {
        let rejected: usize = req
            .rejected_access_token
            .as_ref()
            .and_then(|token| token.expose_secret().strip_prefix("tok-")?.parse().ok())
            .unwrap_or(0);
        Ok(issued(rejected + 1, SECONDS(300)))
    });
    fake.hold();
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));

    let a = spawn_exchange(&cache, request().after_rejection("tok-7")).await;
    let b = spawn_exchange(&cache, request().after_rejection("tok-8")).await;
    fake.release(1);
    assert!(
        token(a.await.unwrap()) == 8,
        "the credential is the expected one"
    );
    settle().await;
    fake.release(1);

    assert!(
        token(b.await.unwrap()) == 9,
        "B issued after A returned tok-8"
    );
    assert_eq!(sent(&fake), vec![(true, Some(7)), (true, Some(8))]);
}

/// A late, older success after a newer rejection is fenced: the rejection
/// stands for its window.
#[tokio::test(start_paused = true)]
async fn a_late_older_success_after_a_newer_rejection_is_fenced() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_exchange(|req| {
        if req.fresh {
            Ok(ClientCredentialsOutcome::Rejected(Rejection::new(
                RejectionReason::InvalidClient,
            )))
        } else {
            Ok(issued(1, SECONDS(300)))
        }
    });
    fake.hold_plain();
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));

    let old = spawn_exchange(&cache, request()).await;
    let forced = cache
        .exchange_client_credentials(ctx(), request().with_fresh(true))
        .await;
    assert!(matches!(forced, Ok(ClientCredentialsOutcome::Rejected(_))));
    fake.release(1);
    assert!(
        token(old.await.unwrap()) == 1,
        "its own caller still gets it"
    );

    let next = cache.exchange_client_credentials(ctx(), request()).await;
    assert!(
        matches!(next, Ok(ClientCredentialsOutcome::Rejected(_))),
        "the older success was not stored"
    );
}

/// During backoff with a live fallback entry, a forced call gets the outage
/// and an ordinary call the entry; neither reaches the resolver.
#[tokio::test(start_paused = true)]
async fn a_forced_call_during_backoff_gets_the_outage_while_ordinary_calls_fall_back() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    fake.mock
        .exchange_returns(Err(CanonicalError::service_unavailable().create()));
    tokio::time::advance(SECONDS(230)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    settle().await;

    let forced = cache
        .exchange_client_credentials(ctx(), request().with_fresh(true))
        .await;
    let ordinary = cache.exchange_client_credentials(ctx(), request()).await;

    assert!(unavailable(&forced));
    assert!(token(ordinary) == 1, "the credential is the expected one");
    assert_eq!(fake.mock.exchange_call_count(), 2);
}

/// A second secret for the same `client_id` is a new key: it loads at once
/// during the first secret's backoff.
#[tokio::test(start_paused = true)]
async fn a_second_secret_loads_during_the_first_ones_backoff() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_exchange(|req| {
        if req.client_secret.expose_secret() == "secret" {
            Err(CanonicalError::service_unavailable().create())
        } else {
            Ok(issued(1, SECONDS(300)))
        }
    });
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);

    let rotated = cache
        .exchange_client_credentials(ctx(), ClientCredentialsRequest::new("svc", "rotated"))
        .await;

    assert!(token(rotated) == 1, "the credential is the expected one");
    assert_eq!(fake.mock.exchange_call_count(), 2);
}

/// After a transient refresh failure the old entry serves only until its
/// hard deadline.
#[tokio::test(start_paused = true)]
async fn a_transient_failure_serves_the_old_entry_only_until_its_hard_deadline() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    fake.mock
        .exchange_returns(Err(CanonicalError::service_unavailable().create()));

    tokio::time::advance(SECONDS(299)).await;
    assert!(
        token(cache.exchange_client_credentials(ctx(), request()).await) == 1,
        "the credential is the expected one"
    );
    settle().await;
    tokio::time::advance(SECONDS(2)).await;
    let past = cache.exchange_client_credentials(ctx(), request()).await;

    assert!(
        unavailable(&past),
        "past the reuse deadline nothing is served"
    );
}

/// A backwards wall-clock jump never extends an S2S entry.
#[tokio::test(start_paused = true)]
async fn a_wall_rewind_never_extends_an_entry() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);

    tokio::time::advance(SECONDS(271)).await;
    time.rewind(SECONDS(200));
    let after = cache.exchange_client_credentials(ctx(), request()).await;

    assert!(token(after) == 2, "reloaded at the monotonic deadline");
}

/// Start `call` up to its first wait, without running it further: a waiter
/// that wakes only after its delivery was published.
fn parked<F: std::future::Future>(call: F) -> std::pin::Pin<Box<F>> {
    use std::task::{Context, Waker};
    let mut call = Box::pin(call);
    let poll = call.as_mut().poll(&mut Context::from_waker(Waker::noop()));
    assert!(poll.is_pending(), "the call waits for its load");
    call
}

/// A `NoStore` credential that expires `in_` from now.
fn expiring_no_store(time: TestTime, in_: Duration) -> ClientCredentialsOutcome {
    ClientCredentialsOutcome::Issued(ClientCredentialsResult::new(
        identity(1).with_expires_at(time.wall_in(in_)),
        CachePolicy::NoStore,
    ))
}

/// F3-9: a parked waiter keeps its key through map pressure, and its
/// expired delivery backs the key off.
#[tokio::test(start_paused = true)]
async fn a_parked_waiter_keeps_its_key_under_pressure() {
    let (fake, time) = (Fake::new(), TestTime::start());
    let expiring = expiring_no_store(time, SECONDS(2));
    fake.mock.on_exchange(move |req| {
        if req.client_id == "svc" {
            Ok(expiring.clone())
        } else {
            Ok(no_store(2))
        }
    });
    let cache = cached(&fake, &options(&json!({ "max_entries": 2 })), time);
    let delayed = parked(cache.exchange_client_credentials(ctx(), request()));
    settle().await;
    for other in ["first", "second", "third"] {
        let answer = cache
            .exchange_client_credentials(ctx(), ClientCredentialsRequest::new(other, "secret"))
            .await;
        assert!(token(answer) == 2, "the credential is the expected one");
    }

    tokio::time::advance(SECONDS(3)).await;
    assert!(unavailable(&delayed.await));
    let next = cache.exchange_client_credentials(ctx(), request()).await;

    assert!(unavailable(&next), "backed off");
    assert_eq!(fake.mock.exchange_call_count(), 4, "no new RPC for the key");
}

/// F3-9 / F3-13: a parked waiter's delivery keeps its unit, so its expiry
/// always becomes a backoff record within the budget, and the hold lasts
/// its full window.
#[tokio::test(start_paused = true)]
async fn a_parked_waiter_keeps_the_unit_its_backoff_needs() {
    let (fake, time) = (Fake::new(), TestTime::start());
    let expiring = expiring_no_store(time, SECONDS(2));
    fake.mock.on_exchange(move |req| {
        if req.client_id == "svc" {
            Ok(expiring.clone())
        } else {
            Ok(issued(2, Duration::from_millis(32_200)))
        }
    });
    let cache = cached(&fake, &options(&json!({ "max_entries": 1 })), time);
    let delayed = parked(cache.exchange_client_credentials(ctx(), request()));
    settle().await;
    let other = cache
        .exchange_client_credentials(ctx(), ClientCredentialsRequest::new("other", "secret"))
        .await;
    assert!(
        unavailable(&other),
        "the parked delivery holds the only unit"
    );

    tokio::time::advance(Duration::from_millis(2100)).await;
    assert!(unavailable(&delayed.await));
    assert_eq!(used_units(&cache), 1, "the unit became the backoff record");
    tokio::time::advance(Duration::from_millis(200)).await;
    let retry = cache.exchange_client_credentials(ctx(), request()).await;

    assert!(unavailable(&retry), "inside the hold");
    assert_eq!(fake.mock.exchange_call_count(), 1);
}

/// F3-9: a parked waiter of an older load never backs off a key a newer
/// load has settled, however much pressure the map is under.
#[tokio::test(start_paused = true)]
async fn a_parked_waiter_never_backs_off_a_newer_generation() {
    let (fake, time) = (Fake::new(), TestTime::start());
    let expiring = expiring_no_store(time, SECONDS(2));
    // Only the first load's credential expires.
    let first = AtomicUsize::new(0);
    fake.mock.on_exchange(move |_| {
        if first.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(expiring.clone())
        } else {
            Ok(no_store(2))
        }
    });
    let cache = cached(&fake, &options(&json!({ "max_entries": 2 })), time);
    let delayed = parked(cache.exchange_client_credentials(ctx(), request()));
    settle().await;
    let forced = cache
        .exchange_client_credentials(ctx(), request().with_fresh(true))
        .await;
    assert!(token(forced) == 2, "the credential is the expected one");
    for other in ["first", "second", "third"] {
        drop(
            cache
                .exchange_client_credentials(ctx(), ClientCredentialsRequest::new(other, "secret"))
                .await,
        );
    }

    tokio::time::advance(SECONDS(3)).await;
    assert!(unavailable(&delayed.await));
    let next = cache.exchange_client_credentials(ctx(), request()).await;

    assert!(token(next) == 2, "the older generation set no backoff");
    assert_eq!(fake.mock.exchange_call_count(), 6);
}

/// F3-13: an issuance already expired at publication is a failure: its
/// parked waiter keeps no pending unit beside the backoff record, so another
/// key starts once the hold ends.
#[tokio::test(start_paused = true)]
async fn an_issuance_expired_at_publication_keeps_no_pending_unit() {
    let (fake, time) = (Fake::new(), TestTime::start());
    let expired = expiring_no_store(time, Duration::ZERO);
    fake.mock.on_exchange(move |req| {
        if req.client_id == "svc" {
            Ok(expired.clone())
        } else {
            Ok(no_store(2))
        }
    });
    let cache = cached(&fake, &options(&json!({ "max_entries": 1 })), time);
    let delayed = parked(cache.exchange_client_credentials(ctx(), request()));
    settle().await;
    assert_eq!(used_units(&cache), 1, "the backoff record only");

    tokio::time::advance(Duration::from_millis(1100)).await;
    let other = cache
        .exchange_client_credentials(ctx(), ClientCredentialsRequest::new("other", "secret"))
        .await;

    assert!(token(other) == 2, "the hold ended and the unit is free");
    assert!(unavailable(&delayed.await));
}
