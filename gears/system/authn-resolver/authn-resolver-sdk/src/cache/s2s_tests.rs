#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::json;
use toolkit_canonical_errors::{CanonicalError, resource_error};

use super::super::CachedAuthNResolver;
use super::super::fake::{
    Fake, TestTime, cached, cached_with_jitter, ctx, identity, parked, poison, settle, within,
};
use crate::contract::AuthNResolverApi;
use crate::error::{Rejection, RejectionReason};
use crate::models::{
    CachePolicy, ClientCredentialsOutcome, ClientCredentialsRequest, ClientCredentialsResult,
    TokenSha256,
};
use crate::options::AuthNClientOptions;
use crate::scopes::ScopeSet;

const SECONDS: fn(u64) -> Duration = Duration::from_secs;

/// A peer's error scope, for categories that need one.
#[resource_error(toolkit_gts::gts_id!("cf.core.authn_resolver.peer_test.v1~"))]
struct Peer;

type Outcome = Result<ClientCredentialsOutcome, CanonicalError>;

fn options(value: &serde_json::Value) -> AuthNClientOptions {
    serde_json::from_value(json!({ "cache": { "s2s": value } })).expect("options")
}

fn request() -> ClientCredentialsRequest {
    ClientCredentialsRequest::new("svc", "secret")
}

/// `request()` asking to replace `token` (compare-and-refresh).
fn replacing(token: &str) -> ClientCredentialsRequest {
    request().replacing(&secrecy::SecretString::from(token.to_owned()))
}

/// The number `n` of the test token `tok-{n}` whose digest `req` carries.
fn replaced(req: &ClientCredentialsRequest) -> Option<usize> {
    let digest = req.replace_if_token_sha256?;
    (0..1000).find(|n| TokenSha256::of(&format!("tok-{n}")) == digest)
}

/// `Issued` with token `tok-{n}`, reusable for `max_age` and expiring then,
/// as a plugin answers (the expiry on the test's wall clock).
fn issued(n: usize, max_age: Duration) -> ClientCredentialsOutcome {
    let expires_at = TestTime::current().map(|time| time.wall_in(max_age));
    let identity = match expires_at {
        Some(expires_at) => identity(1).with_expires_at(expires_at),
        None => identity(1),
    };
    issued_as(n, identity, CachePolicy::MaxAge(max_age))
}

/// `Issued` with token `tok-{n}`, `identity` and `policy`.
fn issued_as(
    n: usize,
    identity: crate::models::WireSecurityContext,
    policy: CachePolicy,
) -> ClientCredentialsOutcome {
    ClientCredentialsOutcome::Issued(ClientCredentialsResult::new(
        identity,
        policy,
        format!("tok-{n}"),
    ))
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
            .expose_secret()
            .strip_prefix("tok-")
            .and_then(|number| number.parse().ok())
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
        .map(|req| (req.fresh, replaced(req)))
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
                "tok-1",
            ),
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
        CachePolicy::MaxAge(SECONDS(120)),
        "max_ttl, without the margin"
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
async fn a_call_past_the_refresh_point_refreshes_in_the_background_with_the_current_digest() {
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
        vec![(false, None), (false, Some(1))],
        "background asks to replace the current token, without fresh"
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
async fn a_replacement_digest_takes_precedence_over_fresh() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    let first = cache.exchange_client_credentials(ctx(), request()).await;
    let replacement = cache
        .exchange_client_credentials(ctx(), replacing("tok-0").with_fresh(true))
        .await;
    assert!(token(first) == 1 && token(replacement) == 1);
    assert_eq!(sent(&fake), vec![(false, None)]);
}

#[tokio::test(start_paused = true)]
async fn compare_and_refresh_returns_a_different_stored_token_without_a_load() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);

    let other = cache
        .exchange_client_credentials(ctx(), replacing("tok-0"))
        .await;
    assert!(token(other) == 1, "the credential is the expected one");
    assert_eq!(fake.mock.exchange_call_count(), 1);

    let replaced = cache
        .exchange_client_credentials(ctx(), replacing("tok-1"))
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
        let n = if req.replace_if_token_sha256.is_some() {
            2
        } else {
            1
        };
        Ok(issued(n, SECONDS(300)))
    });
    fake.hold();
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));

    let plain = spawn_exchange(&cache, request()).await;
    let conditional = spawn_exchange(&cache, replacing("tok-1")).await;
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

/// C-1: an ordinary miss waits for 401 recovery. A newer plain load could
/// otherwise fetch the rejected token and overwrite its replacement.
async fn ordinary_behind_a_conditional(
    conditional_answer: Outcome,
) -> (Arc<Fake>, Outcome, Outcome, Outcome) {
    let (fake, time) = (Fake::new(), TestTime::start());
    // The plugin still serves tok-1 to plain requests; a conditional one
    // gets `conditional_answer`.
    fake.mock.on_exchange(move |req| {
        if req.replace_if_token_sha256.is_some() {
            conditional_answer.clone()
        } else {
            Ok(issued(1, SECONDS(300)))
        }
    });
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));
    assert!(
        token(cache.exchange_client_credentials(ctx(), request()).await) == 1,
        "the entry holds tok-1"
    );

    fake.hold();
    let conditional = spawn_exchange(&cache, replacing("tok-1")).await;
    let ordinary = spawn_exchange(&cache, request()).await;
    assert_eq!(
        fake.mock.exchange_call_count(),
        2,
        "the ordinary caller waits without a request of its own"
    );
    fake.release(1);
    let (conditional, ordinary) = (conditional.await.unwrap(), ordinary.await.unwrap());
    let next = cache.exchange_client_credentials(ctx(), request()).await;
    assert_eq!(
        fake.mock.exchange_call_count(),
        2,
        "no request after the recovery"
    );
    (fake, conditional, ordinary, next)
}

#[tokio::test(start_paused = true)]
async fn an_ordinary_miss_during_a_recovery_gets_the_replacement() {
    let (_fake, conditional, ordinary, next) =
        ordinary_behind_a_conditional(Ok(issued(2, SECONDS(300)))).await;
    assert!(
        token(conditional) == 2,
        "the recovering caller gets the replacement"
    );
    assert!(
        token(ordinary) == 2,
        "the waiting caller gets the replacement"
    );
    assert!(
        token(next) == 2,
        "the replacement is stored, not the rejected token"
    );
}

#[tokio::test(start_paused = true)]
async fn an_ordinary_miss_during_a_recovery_gets_its_rejection() {
    let (_fake, conditional, ordinary, next) = ordinary_behind_a_conditional(Ok(
        ClientCredentialsOutcome::Rejected(Rejection::new(RejectionReason::InvalidClient)),
    ))
    .await;
    for outcome in [conditional, ordinary, next] {
        assert!(
            matches!(outcome, Ok(ClientCredentialsOutcome::Rejected(r)) if r.reason == RejectionReason::InvalidClient),
            "the rejection holds for the window; the rejected token is not served again"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn an_ordinary_miss_during_a_recovery_outage_gets_the_entry_back() {
    let (_fake, conditional, ordinary, next) =
        ordinary_behind_a_conditional(Err(CanonicalError::service_unavailable().create())).await;
    assert!(
        unavailable(&conditional),
        "the recovering caller never gets the old token"
    );
    assert!(
        token(ordinary) == 1,
        "an outage puts the entry back for ordinary callers"
    );
    assert!(token(next) == 1, "the entry keeps serving");
}

#[tokio::test(start_paused = true)]
async fn a_plain_fresh_caller_never_joins_a_conditional_load() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    fake.hold();
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));

    let conditional = spawn_exchange(&cache, replacing("tok-0")).await;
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

    // First backoff: within [1s, 2s], 1.5s at jitter 0.5.
    tokio::time::advance(Duration::from_millis(1400)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    assert_eq!(fake.mock.exchange_call_count(), 1, "at least min_backoff");
    tokio::time::advance(Duration::from_millis(200)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    assert_eq!(fake.mock.exchange_call_count(), 2);
    // Second backoff: within [2s, 4s], 3s.
    tokio::time::advance(Duration::from_millis(2800)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    assert_eq!(fake.mock.exchange_call_count(), 2, "the backoff grew");
    tokio::time::advance(Duration::from_millis(300)).await;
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
        .exchange_returns(Ok(ClientCredentialsOutcome::Rejected(
            Rejection::new(RejectionReason::InvalidClient)
                .with_cache(CachePolicy::MaxAge(SECONDS(60))),
        )));
    let forced = cache
        .exchange_client_credentials(ctx(), request().with_fresh(true))
        .await;
    let plain = cache.exchange_client_credentials(ctx(), request()).await;

    for outcome in [forced, plain] {
        assert!(
            matches!(outcome, Ok(ClientCredentialsOutcome::Rejected(r)) if r.reason == RejectionReason::InvalidClient && r.cache == CachePolicy::NoStore),
            "neither the exchange nor its backoff grants reuse"
        );
    }
    assert_eq!(fake.mock.exchange_call_count(), 2);
}

/// Any error of a background refresh keeps the live entry for ordinary
/// callers until its own reuse ends; the window is not extended.
#[tokio::test(start_paused = true)]
async fn a_failed_background_refresh_keeps_serving_the_live_entry_until_it_ends() {
    for error in [
        CanonicalError::service_unavailable().create(),
        CanonicalError::internal("boom").create(),
        Peer::unknown("boom").create(),
        Peer::resource_exhausted("quota")
            .with_quota_violation("resolver", "quota")
            .create(),
        Peer::aborted("boom")
            .with_resource("resolver")
            .with_reason("ABORTED")
            .create(),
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

        assert_eq!(fake.mock.exchange_call_count(), 2, "one failed refresh");
        assert_eq!(
            policy(&after),
            CachePolicy::MaxAge(SECONDS(70)),
            "the entry serves the rest of its own window (300s reuse - 230s)"
        );
        assert!(token(after) == 1, "the live entry serves");

        // Past the window nothing is served: the error did not extend it, and
        // the backoff (at most 2s here) has ended, so a new load runs.
        tokio::time::advance(SECONDS(70)).await;
        let ended = cache.exchange_client_credentials(ctx(), request()).await;
        assert!(ended.is_err(), "the failing resolver answers the new load");
        assert_eq!(fake.mock.exchange_call_count(), 3);
    }
}

/// A failed background refresh is logged once, by category, without the
/// peer's text.
#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn a_failed_background_refresh_is_logged_by_category_only() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    fake.mock
        .exchange_returns(Err(CanonicalError::internal("peer-text-7c1e").create()));
    tokio::time::advance(SECONDS(230)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    settle().await;

    assert!(logs_contain("S2S background refresh failed"));
    assert!(logs_contain("retained=true"));
    assert!(logs_contain("superseded=false"));
    assert!(!logs_contain("peer-text-7c1e"), "no peer text in the logs");
}

/// A conditional caller that joined a failing background refresh gets its
/// error; ordinary callers keep the entry.
#[tokio::test(start_paused = true)]
async fn a_conditional_caller_joining_a_failed_background_refresh_gets_the_error() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    fake.mock
        .exchange_returns(Err(CanonicalError::internal("boom").create()));
    fake.hold_plain();
    tokio::time::advance(SECONDS(230)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    settle().await;

    let conditional = spawn_exchange(&cache, replacing("tok-1")).await;
    fake.release(1);
    let conditional = conditional.await.unwrap();
    let ordinary = cache.exchange_client_credentials(ctx(), request()).await;

    assert!(
        matches!(conditional, Err(CanonicalError::Internal { .. })),
        "the conditional caller gets the load's own error"
    );
    assert!(
        token(ordinary) == 1,
        "an ordinary caller gets the live entry"
    );
    assert_eq!(
        fake.mock.exchange_call_count(),
        2,
        "the conditional caller joined"
    );
}

/// A full token store evicts its least recently used token: a new key is
/// loaded, never refused.
#[tokio::test(start_paused = true)]
async fn a_full_token_store_evicts_the_least_recently_used_token() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    let cache = cached(&fake, &options(&json!({ "max_entries": 2 })), time);
    let other = |n: usize| ClientCredentialsRequest::new(format!("other-{n}"), "secret");
    assert_eq!(
        token(cache.exchange_client_credentials(ctx(), request()).await),
        1
    );
    assert_eq!(
        token(cache.exchange_client_credentials(ctx(), other(1)).await),
        2
    );
    // `svc` is now the most recently used.
    assert_eq!(
        token(cache.exchange_client_credentials(ctx(), request()).await),
        1
    );

    let admitted = cache.exchange_client_credentials(ctx(), other(2)).await;

    assert!(token(admitted) == 3, "a full store admits a new key");
    assert!(
        token(cache.exchange_client_credentials(ctx(), request()).await) == 1,
        "the recently used token stays"
    );
    assert!(
        token(cache.exchange_client_credentials(ctx(), other(1)).await) == 4,
        "the least recently used one was evicted"
    );
    assert_eq!(fake.mock.exchange_call_count(), 4);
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
                "tok-1",
            ),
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
    let original = old.await.unwrap();
    assert_eq!(policy(&original), CachePolicy::NoStore);
    assert_eq!(token(original), 1);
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
        ClientCredentialsResult::new(identity(1), CachePolicy::NoStore, "tok-1"),
        // A reusable token identical to the rejected one.
        ClientCredentialsResult::new(identity(1), CachePolicy::MaxAge(SECONDS(300)), "tok-0"),
    ];
    for plain in ineligible {
        let (fake, time) = (Fake::new(), TestTime::start());
        fake.mock.on_exchange(move |req| {
            if req.replace_if_token_sha256.is_some() {
                Ok(issued(9, SECONDS(300)))
            } else {
                Ok(ClientCredentialsOutcome::Issued(plain.clone()))
            }
        });
        fake.hold();
        let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));

        let ordinary = spawn_exchange(&cache, request()).await;
        let conditional = spawn_exchange(&cache, replacing("tok-0")).await;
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
        .exchange_client_credentials(ctx(), replacing("tok-0"))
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
    let key = key_of(&cache, "svc");
    // Parked callers keep each generation's delivery, and so its record.
    let first_caller = parked(cache.exchange_client_credentials(ctx(), request()));
    settle().await;
    let first = s2s.shared.lock().loads[&key].floor;
    tokio::time::advance(SECONDS(300)).await;
    let second_caller = parked(cache.exchange_client_credentials(ctx(), request()));
    settle().await;
    let second = s2s.shared.lock().loads[&key].floor;
    assert!(second > first, "a newer generation settled");

    s2s.fail_delivery(&key, first);
    assert!(
        token(cache.exchange_client_credentials(ctx(), request()).await) == 2,
        "older: ignored"
    );

    s2s.fail_delivery(&key, second);
    s2s.fail_delivery(&key, second);
    assert!(unavailable(
        &cache.exchange_client_credentials(ctx(), request()).await
    ));
    assert_eq!(fake.mock.exchange_call_count(), 2, "backed off, no new RPC");
    assert_eq!(
        s2s.shared.lock().stores.active[&key].failures,
        1,
        "counted once"
    );
    drop((first_caller, second_caller));
}

/// F3-10: with `max_ttl = 0` a conditional call is still sent fresh, with its token.
#[tokio::test(start_paused = true)]
async fn the_bypass_keeps_conditional_semantics() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    let cache = cached(&fake, &options(&json!({ "max_ttl": "0s" })), time);

    drop(
        cache
            .exchange_client_credentials(ctx(), replacing("tok-0"))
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
                "tok-1",
            ),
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

/// F3-13: `max_in_flight` counts every running load: a key with an ordinary
/// and a forced load in flight fills `max_in_flight = 2`.
#[tokio::test(start_paused = true)]
async fn the_load_limit_counts_every_running_load() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    fake.hold();
    let cache = Arc::new(cached(
        &fake,
        &options(&json!({ "max_in_flight": 2 })),
        time,
    ));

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
                ClientCredentialsResult::new(identity(1), CachePolicy::NoStore, "tok-2"),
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
    ClientCredentialsOutcome::Issued(ClientCredentialsResult::new(
        identity(1),
        CachePolicy::NoStore,
        format!("tok-{n}"),
    ))
}

/// F3-9 (reopened): unrelated admissions, however many, never forget the
/// generation a parked waiter needs to record its expired delivery.
#[tokio::test(start_paused = true)]
async fn an_unrelated_admission_keeps_the_generation_of_a_parked_delivery() {
    let (fake, time) = (Fake::new(), TestTime::start());
    let expiring = expiring_no_store(time, SECONDS(300));
    fake.mock.on_exchange(move |req| {
        if req.client_id == "svc" {
            Ok(expiring.clone())
        } else {
            Ok(no_store(2))
        }
    });
    let cache = cached(&fake, &options(&json!({ "max_entries": 1 })), time);
    let s2s = &cache.s2s;
    let key = key_of(&cache, "svc");
    let delayed = parked(cache.exchange_client_credentials(ctx(), request()));
    settle().await;
    let published = s2s.shared.lock().loads[&key].floor;
    for n in 0..8 {
        let other = ClientCredentialsRequest::new(format!("other-{n}"), "secret");
        assert_eq!(
            token(cache.exchange_client_credentials(ctx(), other).await),
            2
        );
    }

    s2s.fail_delivery(&key, published);
    let next = cache.exchange_client_credentials(ctx(), request()).await;

    assert!(unavailable(&next), "backed off");
    assert_eq!(fake.mock.exchange_call_count(), 9, "no new RPC for the key");
    drop(delayed);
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
    tokio::time::advance(Duration::from_millis(1600)).await;
    drop(
        cache
            .exchange_client_credentials(ctx(), ClientCredentialsRequest::new("other", "secret"))
            .await,
    );
    drop(cache.exchange_client_credentials(ctx(), request()).await);

    let retry = cache.exchange_client_credentials(ctx(), request()).await;
    // Second failure: within [2s, 4s], 3s at jitter 0.5.
    assert_eq!(retry.unwrap_err().retry_after_seconds(), Some(3));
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

/// F3-13 (reopened): a second load on the same key needs a place too.
#[tokio::test(start_paused = true)]
async fn a_second_load_on_a_key_needs_its_own_place() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    fake.hold();
    let cache = Arc::new(cached(
        &fake,
        &options(&json!({ "max_in_flight": 1 })),
        time,
    ));

    let ordinary = spawn_exchange(&cache, request()).await;
    let forced = cache
        .exchange_client_credentials(ctx(), request().with_fresh(true))
        .await;

    assert!(unavailable(&forced));
    assert_eq!(fake.mock.exchange_call_count(), 1);
    fake.release(1);
    drop(ordinary.await.unwrap());
}

/// F3-13 (reopened): a running background refresh takes a load place, a
/// refresh that does not fit the load limit waits while the entry serves,
/// and a full token store never holds a refresh back.
#[tokio::test(start_paused = true)]
async fn the_load_limit_covers_background_refresh_but_the_token_store_does_not() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = Arc::new(cached(
        &fake,
        &options(&json!({ "max_in_flight": 1 })),
        time,
    ));
    let other = || ClientCredentialsRequest::new("other", "secret");
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    tokio::time::advance(SECONDS(230)).await;
    fake.hold();
    assert!(
        token(cache.exchange_client_credentials(ctx(), request()).await) == 1,
        "the credential is the expected one"
    );
    settle().await;
    assert_eq!(fake.mock.exchange_call_count(), 2, "the refresh runs");

    let refused = cache.exchange_client_credentials(ctx(), other()).await;
    assert!(unavailable(&refused), "the refresh holds the only place");
    assert_eq!(fake.mock.exchange_call_count(), 2);
    fake.release(1);
    settle().await;

    // The only place is taken by another key's load: the refresh waits.
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = Arc::new(cached(
        &fake,
        &options(&json!({ "max_in_flight": 1 })),
        time,
    ));
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    tokio::time::advance(SECONDS(230)).await;
    fake.hold();
    let held = spawn_exchange(&cache, other()).await;
    assert!(
        token(cache.exchange_client_credentials(ctx(), request()).await) == 1,
        "the entry serves"
    );
    settle().await;
    assert_eq!(
        fake.mock.exchange_call_count(),
        2,
        "no room for the refresh"
    );
    fake.release(1);
    drop(within(held).await.unwrap());

    // One stored token: the full store does not hold its refresh back.
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = cached(&fake, &options(&json!({ "max_entries": 1 })), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    tokio::time::advance(SECONDS(230)).await;
    assert_eq!(
        token(cache.exchange_client_credentials(ctx(), request()).await),
        1
    );
    settle().await;
    assert_eq!(fake.mock.exchange_call_count(), 2, "the refresh ran");
    assert_eq!(
        token(cache.exchange_client_credentials(ctx(), request()).await),
        2
    );
}

/// `(running loads, delivering loads, open backoff windows)`.
fn held(cache: &CachedAuthNResolver) -> (usize, usize, usize) {
    let state = cache.s2s.shared.lock();
    (state.running, state.pending, state.stores.active.len())
}

/// The cache key of `client_id` with the test secret and no scopes.
fn key_of(cache: &CachedAuthNResolver, client_id: &str) -> super::Key {
    super::Key {
        client_id: client_id.to_owned(),
        secret: cache.s2s.mac.as_ref().unwrap().sign(b"secret").unwrap(),
        scopes: None,
    }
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
    tokio::time::advance(Duration::from_millis(1600)).await;
    fake.mock.exchange_returns(Ok(no_store(1)));
    assert!(
        token(cache.exchange_client_credentials(ctx(), request()).await) == 1,
        "the credential is the expected one"
    );

    fake.mock.exchange_returns(fail());
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    tokio::time::advance(Duration::from_millis(1600)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);

    assert_eq!(
        fake.mock.exchange_call_count(),
        4,
        "back to the first window (1.5s), not the second (3s)"
    );
}

/// C-10: jitter the first retry too. Check the backoff and refresh ranges.
#[tokio::test(start_paused = true)]
async fn jitter_bounds_the_backoff_and_the_refresh_point() {
    for (jitter, first, second) in [(0.0, 1, 2), (0.999, 2, 4)] {
        let (fake, time) = (Fake::new(), TestTime::start());
        fake.mock
            .exchange_returns(Err(CanonicalError::service_unavailable().create()));
        let cache = cached_with_jitter(&fake, &AuthNClientOptions::default(), time, jitter);
        drop(cache.exchange_client_credentials(ctx(), request()).await);
        // First failure: within [1s, 2s].
        let retry = cache.exchange_client_credentials(ctx(), request()).await;
        assert_eq!(retry.unwrap_err().retry_after_seconds(), Some(first));
        tokio::time::advance(SECONDS(5)).await;
        drop(cache.exchange_client_credentials(ctx(), request()).await);
        // Second failure: within [2s, 4s].
        let retry = cache.exchange_client_credentials(ctx(), request()).await;
        assert_eq!(retry.unwrap_err().retry_after_seconds(), Some(second));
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
        vec![(false, None), (false, Some(1)), (true, None)]
    );
}

/// Conditional callers with different rejected tokens: B never gets its own
/// rejected token back without an issuance attempt.
#[tokio::test(start_paused = true)]
async fn conditional_callers_with_different_rejected_tokens() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_exchange(|req| {
        let rejected: usize = replaced(req).unwrap_or(0);
        Ok(issued(rejected + 1, SECONDS(300)))
    });
    fake.hold();
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));

    let a = spawn_exchange(&cache, replacing("tok-7")).await;
    let b = spawn_exchange(&cache, replacing("tok-8")).await;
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
    // A replacement request joins the plain load before the forced rejection.
    let conditional = spawn_exchange(&cache, replacing("tok-2")).await;
    assert_eq!(fake.mock.exchange_call_count(), 1);
    let forced = cache
        .exchange_client_credentials(ctx(), request().with_fresh(true))
        .await;
    assert!(matches!(forced, Ok(ClientCredentialsOutcome::Rejected(_))));
    fake.release(1);
    let original = old.await.unwrap();
    // The original caller can finish its call, but must not cache the superseded token.
    assert_eq!(policy(&original), CachePolicy::NoStore);
    assert_eq!(token(original), 1, "its own caller still gets it");
    assert!(
        matches!(
            within(conditional).await.unwrap(),
            Ok(ClientCredentialsOutcome::Rejected(_))
        ),
        "the conditional caller must not take the superseded token as a replacement"
    );
    assert_eq!(
        fake.mock.exchange_call_count(),
        2,
        "the rejection still applies"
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

/// R-1: after waiting for a conditional load, an ordinary miss must see
/// the newest entry even if the original replacement has expired.
#[tokio::test(start_paused = true)]
async fn a_stepping_waiter_ignores_the_expired_delivery_it_waited_on() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_exchange(|req| {
        Ok(if req.replace_if_token_sha256.is_some() {
            issued(2, SECONDS(60))
        } else if req.fresh {
            issued(3, SECONDS(300))
        } else {
            issued(1, SECONDS(300))
        })
    });
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));
    assert!(
        token(cache.exchange_client_credentials(ctx(), request()).await) == 1,
        "the entry holds tok-1"
    );

    fake.hold();
    let conditional = spawn_exchange(&cache, replacing("tok-1")).await;
    let ordinary = parked(cache.exchange_client_credentials(ctx(), request()));
    fake.release(1);
    assert!(token(conditional.await.unwrap()) == 2, "the replacement");
    fake.release(1);
    let forced = cache
        .exchange_client_credentials(ctx(), request().with_fresh(true))
        .await;
    assert!(token(forced) == 3, "a newer token is stored");
    tokio::time::advance(SECONDS(61)).await;

    assert!(
        token(ordinary.await) == 3,
        "the waiter looks again instead of failing on the expired replacement"
    );
    assert_eq!(fake.mock.exchange_call_count(), 3, "no request of its own");
}

/// C-16: an issued but empty token is a failed load, never stored and so
/// never offered by the conditional shortcut.
#[tokio::test(start_paused = true)]
async fn an_empty_issued_token_is_a_failed_load() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_exchange(|_| {
        Ok(ClientCredentialsOutcome::Issued(
            ClientCredentialsResult::new(identity(1), CachePolicy::MaxAge(SECONDS(300)), ""),
        ))
    });
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    for req in [request(), replacing("tok-1")] {
        assert!(
            matches!(
                cache.exchange_client_credentials(ctx(), req).await,
                Err(CanonicalError::Internal { .. } | CanonicalError::ServiceUnavailable { .. })
            ),
            "never an issued empty token"
        );
    }
    assert_eq!(
        fake.mock.exchange_call_count(),
        1,
        "the second call is in backoff"
    );
}

/// C-3: a token with 2s left when the call started, answered after 3s while
/// the wall clock was set back meanwhile, is not delivered. Cached and bypass.
#[tokio::test(start_paused = true)]
async fn a_wall_rewind_during_the_call_does_not_revive_an_expired_token() {
    for max_ttl in ["1h", "0s"] {
        let (fake, time) = (Fake::new(), TestTime::start());
        fake.mock.exchange_returns(Ok(issued(1, SECONDS(2))));
        fake.hold();
        let cache = Arc::new(cached(
            &fake,
            &options(&json!({ "max_ttl": max_ttl })),
            time,
        ));
        let call = spawn_exchange(&cache, request()).await;
        tokio::time::advance(SECONDS(3)).await;
        time.rewind(SECONDS(10));
        fake.release(1);

        assert!(
            unavailable(&call.await.unwrap()),
            "max_ttl {max_ttl}: an expired token is never delivered"
        );
    }
}

/// C-9: rolling back the clock cannot revive an entry observed ended, even
/// when the load that followed failed.
#[tokio::test(start_paused = true)]
async fn an_ended_entry_stays_ended_after_a_rewind() {
    let (fake, time) = (Fake::new(), TestTime::start());
    let calls = AtomicUsize::new(0);
    fake.mock
        .on_exchange(move |_| match calls.fetch_add(1, Ordering::SeqCst) {
            0 => Ok(issued(1, SECONDS(300))),
            1 => Err(CanonicalError::service_unavailable().create()),
            _ => Ok(issued(3, SECONDS(300))),
        });
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    assert!(
        token(cache.exchange_client_credentials(ctx(), request()).await) == 1,
        "the entry holds tok-1"
    );

    time.jump(SECONDS(400));
    assert!(
        unavailable(&cache.exchange_client_credentials(ctx(), request()).await),
        "tok-1 observed ended; its replacement failed"
    );
    tokio::time::advance(SECONDS(3)).await;
    time.rewind(SECONDS(400));

    let again = cache.exchange_client_credentials(ctx(), request()).await;
    assert!(token(again) == 3, "tok-1 is not revived");
    assert_eq!(fake.mock.exchange_call_count(), 3);
}

/// R-1: an entry that ended (on the wall clock) while its background refresh
/// ran is not kept by the refresh's failure, so a rewind cannot revive it.
#[tokio::test(start_paused = true)]
async fn a_failed_refresh_does_not_keep_an_entry_that_ended_meanwhile() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    fake.mock
        .exchange_returns(Err(CanonicalError::internal("boom").create()));
    fake.hold_plain();
    tokio::time::advance(SECONDS(230)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    settle().await;

    time.jump(SECONDS(400));
    fake.release(1);
    settle().await;
    time.rewind(SECONDS(400));

    let after = cache.exchange_client_credentials(ctx(), request()).await;
    assert!(
        unavailable(&after),
        "tok-1 is not revived; the key backs off"
    );
    assert_eq!(fake.mock.exchange_call_count(), 2);
}

/// C-10: the backoff window runs on the monotonic clock only; a wall-clock
/// jump does not end it early.
#[tokio::test(start_paused = true)]
async fn a_wall_jump_does_not_end_the_backoff() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock
        .exchange_returns(Err(CanonicalError::service_unavailable().create()));
    let cache = cached(
        &fake,
        &options(&json!({ "min_backoff": "30s", "max_backoff": "60s" })),
        time,
    );
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    time.jump(SECONDS(3600));
    let held = cache.exchange_client_credentials(ctx(), request()).await;
    assert!(
        held.unwrap_err()
            .retry_after_seconds()
            .is_some_and(|s| s >= 30),
        "still inside the window"
    );
    assert_eq!(
        fake.mock.exchange_call_count(),
        1,
        "no call during the window"
    );
}

/// R-7: expiry observed while joining a load survives a clock rollback.
#[tokio::test(start_paused = true)]
async fn an_expiry_observed_by_a_joining_miss_is_final() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));
    assert!(
        token(cache.exchange_client_credentials(ctx(), request()).await) == 1,
        "the entry holds tok-1"
    );
    fake.hold();
    tokio::time::advance(SECONDS(230)).await;
    assert!(
        token(cache.exchange_client_credentials(ctx(), request()).await) == 1,
        "the call that starts the (held) refresh"
    );

    time.jump(SECONDS(400));
    let first = parked(cache.exchange_client_credentials(ctx(), request()));
    time.rewind(SECONDS(400));
    let second = parked(cache.exchange_client_credentials(ctx(), request()));
    fake.release(1);

    assert!(
        token(first.await) == 2,
        "the refresh answers the first miss"
    );
    assert!(
        token(second.await) == 2,
        "and the second: tok-1 stays ended"
    );
    assert_eq!(fake.mock.exchange_call_count(), 2);
}

/// A `NoStore` credential that expires `in_` from now.
fn expiring_no_store(time: TestTime, in_: Duration) -> ClientCredentialsOutcome {
    ClientCredentialsOutcome::Issued(ClientCredentialsResult::new(
        identity(1).with_expires_at(time.wall_in(in_)),
        CachePolicy::NoStore,
        "tok-1",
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
    let cache = cached(
        &fake,
        &options(&json!({ "max_entries": 1, "max_in_flight": 1 })),
        time,
    );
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

/// F3-9 / F3-13: a parked waiter's delivery holds a backoff reservation, so
/// its expiry always becomes a window within `max_backoffs`, and the hold
/// lasts its full window.
#[tokio::test(start_paused = true)]
async fn a_parked_waiter_keeps_the_reservation_its_backoff_needs() {
    let (fake, time) = (Fake::new(), TestTime::start());
    let expiring = expiring_no_store(time, SECONDS(2));
    fake.mock.on_exchange(move |req| {
        if req.client_id == "svc" {
            Ok(expiring.clone())
        } else {
            Ok(issued(2, Duration::from_millis(32_200)))
        }
    });
    let cache = cached(&fake, &options(&json!({ "max_backoffs": 1 })), time);
    let delayed = parked(cache.exchange_client_credentials(ctx(), request()));
    settle().await;
    assert_eq!(held(&cache), (0, 1, 0), "one delivering load");
    let other = cache
        .exchange_client_credentials(ctx(), ClientCredentialsRequest::new("other", "secret"))
        .await;
    assert!(
        unavailable(&other),
        "the parked delivery holds the only reservation"
    );

    tokio::time::advance(Duration::from_millis(2100)).await;
    assert!(unavailable(&delayed.await));
    assert_eq!(held(&cache), (0, 0, 1), "the reservation became the window");
    tokio::time::advance(Duration::from_millis(200)).await;
    let retry = cache.exchange_client_credentials(ctx(), request()).await;

    assert!(unavailable(&retry), "inside the hold");
    assert_eq!(fake.mock.exchange_call_count(), 1);
}

/// A parked delivery of the stored token holds the only backoff reservation:
/// a forced call is refused without setting the entry aside, so it serves on.
#[tokio::test(start_paused = true)]
async fn a_forced_call_beside_a_parked_delivery_of_the_stored_token_is_refused() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    let cache = cached(&fake, &options(&json!({ "max_backoffs": 1 })), time);
    let delayed = parked(cache.exchange_client_credentials(ctx(), request()));
    settle().await;
    assert_eq!(held(&cache), (0, 1, 0));

    let forced = cache
        .exchange_client_credentials(ctx(), request().with_fresh(true))
        .await;

    assert!(unavailable(&forced), "no reservation for the forced load");
    assert!(
        token(cache.exchange_client_credentials(ctx(), request()).await) == 1,
        "the entry still serves"
    );
    assert_eq!(fake.mock.exchange_call_count(), 1);
    assert!(
        token(delayed.await) == 1,
        "the parked caller still gets its token"
    );
    assert_eq!(held(&cache), (0, 0, 0), "taking the delivery released it");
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
/// parked waiter holds no delivery beside the backoff window, so another
/// key starts once the window closes.
#[tokio::test(start_paused = true)]
async fn an_issuance_expired_at_publication_holds_no_delivery() {
    let (fake, time) = (Fake::new(), TestTime::start());
    let expired = expiring_no_store(time, Duration::ZERO);
    fake.mock.on_exchange(move |req| {
        if req.client_id == "svc" {
            Ok(expired.clone())
        } else {
            Ok(no_store(2))
        }
    });
    let cache = cached(&fake, &options(&json!({ "max_backoffs": 1 })), time);
    let delayed = parked(cache.exchange_client_credentials(ctx(), request()));
    settle().await;
    assert_eq!(held(&cache), (0, 0, 1), "the backoff window only");

    tokio::time::advance(Duration::from_millis(1600)).await;
    let other = cache
        .exchange_client_credentials(ctx(), ClientCredentialsRequest::new("other", "secret"))
        .await;

    assert!(token(other) == 2, "the window closed and freed its place");
    assert!(unavailable(&delayed.await));
}

// ------------------------------------------------------- reuse lifetime

/// The reuse of a result delivered `answered` after the RPC started, with
/// `policy` and an expiry `expires_in` after the RPC start, under default
/// settings.
async fn reuse_of_answer(
    answered: Duration,
    policy: CachePolicy,
    expires_in: Option<Duration>,
) -> CachePolicy {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_exchange(move |_| {
        let identity = match expires_in {
            Some(left) => identity(1).with_expires_at(time.wall_in(left)),
            None => identity(1),
        };
        Ok(issued_as(1, identity, policy))
    });
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));
    // The answer is computed when the RPC reaches the resolver; a slow RPC is
    // modelled by moving the clock before that.
    fake.hold();
    let call = spawn_exchange(&cache, request()).await;
    tokio::time::advance(answered).await;
    // One answer for this load, one for the check below if it loads again.
    fake.release(2);
    let delivered = policy_of(&call.await.unwrap());
    let again = cache.exchange_client_credentials(ctx(), request()).await;
    let calls = fake.mock.exchange_call_count();
    if delivered == CachePolicy::NoStore {
        assert!(calls == 2, "an unstorable result is loaded again");
    } else {
        assert!(calls == 1, "a reusable result is stored");
        assert!(
            policy_of(&again) == delivered,
            "the stored entry answers what the load delivered"
        );
    }
    delivered
}

fn policy_of(outcome: &Outcome) -> CachePolicy {
    policy(outcome)
}

/// authn-resolver DESIGN §4.1: `min(RPC start + MaxAge, RPC start + max_ttl, expires_at −
/// safety_margin)`; the expiry term is absent when `expires_at` is unknown.
#[tokio::test(start_paused = true)]
async fn the_safety_margin_applies_to_the_expiry_only() {
    let max_age = |s| CachePolicy::MaxAge(SECONDS(s));
    let cases = [
        // A 60s token, cold (issued now) and warm (a plugin hit with 40s left).
        (
            "60s cold",
            Duration::ZERO,
            max_age(60),
            Some(SECONDS(60)),
            max_age(30),
        ),
        (
            "60s warm",
            Duration::ZERO,
            max_age(40),
            Some(SECONDS(40)),
            max_age(10),
        ),
        (
            "45s token",
            Duration::ZERO,
            max_age(45),
            Some(SECONDS(45)),
            max_age(15),
        ),
        (
            "MaxAge shorter",
            Duration::ZERO,
            max_age(20),
            Some(SECONDS(3600)),
            max_age(20),
        ),
        (
            "unknown expiry",
            Duration::ZERO,
            max_age(60),
            None,
            max_age(60),
        ),
        (
            "a token inside the margin",
            Duration::ZERO,
            max_age(20),
            Some(SECONDS(20)),
            CachePolicy::NoStore,
        ),
    ];
    for (name, answered, policy, expires_in, expected) in cases {
        let got = reuse_of_answer(answered, policy, expires_in).await;
        assert!(got == expected, "{name}: unexpected reuse");
    }
}

/// `MaxAge` and `max_ttl` count from the RPC start, the expiry is absolute:
/// a slow RPC shortens the first two, not the third.
#[tokio::test(start_paused = true)]
async fn a_slow_rpc_counts_max_age_from_its_start() {
    let short = reuse_of_answer(
        SECONDS(10),
        CachePolicy::MaxAge(SECONDS(20)),
        Some(SECONDS(3600)),
    )
    .await;
    assert!(
        short == CachePolicy::MaxAge(SECONDS(10)),
        "MaxAge from the RPC start"
    );
    // A 60s token issued 10s into the RPC: it expires 70s after the start.
    let token = reuse_of_answer(
        SECONDS(10),
        CachePolicy::MaxAge(SECONDS(60)),
        Some(SECONDS(70)),
    )
    .await;
    assert!(
        token == CachePolicy::MaxAge(SECONDS(30)),
        "expires_at minus the margin, an absolute bound"
    );
}

// ------------------------------------------------------- no progress

/// A resolver answering `tok-1` with `MaxAge` 100s expiring at a fixed wall
/// instant first, then whatever `next` gives for each later call (by the
/// number of the call, from 1).
fn answering(
    fake: &Fake,
    time: TestTime,
    next: impl Fn(usize, TestTime, time::UtcDateTime) -> ClientCredentialsOutcome
    + Send
    + Sync
    + 'static,
) {
    let expires_at = time.wall_in(SECONDS(100));
    let calls = AtomicUsize::new(0);
    fake.mock.on_exchange(move |_| {
        let n = calls.fetch_add(1, Ordering::SeqCst);
        Ok(if n == 0 {
            issued_as(
                1,
                identity(1).with_expires_at(expires_at),
                CachePolicy::MaxAge(SECONDS(100)),
            )
        } else {
            next(n, time, expires_at)
        })
    });
}

/// The same bearer answered `NoStore` by a background load retires the entry:
/// the next call is an ordinary load.
#[tokio::test(start_paused = true)]
async fn the_same_bearer_answered_no_store_retires_the_entry() {
    let (fake, time) = (Fake::new(), TestTime::start());
    answering(&fake, time, |n, _, expires_at| {
        let identity = identity(1).with_expires_at(expires_at);
        if n == 1 {
            issued_as(1, identity, CachePolicy::NoStore)
        } else {
            issued_as(2, identity, CachePolicy::MaxAge(SECONDS(40)))
        }
    });
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    // Reuse 70s (expiry − 30s margin): the refresh point is at 52.5s.
    tokio::time::advance(SECONDS(53)).await;
    let during = cache.exchange_client_credentials(ctx(), request()).await;
    assert!(
        token(during) == 1,
        "the entry serves the caller that starts the refresh"
    );
    settle().await;
    assert_eq!(fake.mock.exchange_call_count(), 2, "one background load");

    let next = cache.exchange_client_credentials(ctx(), request()).await;
    assert!(token(next) == 2, "the retired entry is not served");
    assert_eq!(fake.mock.exchange_call_count(), 3, "an ordinary load");
}

/// The same bearer with an equal deadline: stored, the next background attempt
/// is no earlier than `min_backoff`, and no other call is suppressed.
#[tokio::test(start_paused = true)]
async fn no_progress_defers_the_next_background_attempt_by_min_backoff() {
    for distinct in [false, true] {
        let (fake, time) = (Fake::new(), TestTime::start());
        answering(&fake, time, move |n, _, expires_at| {
            // The same expiry; from the second call on, the token may differ.
            let token = if distinct { n + 1 } else { 1 };
            issued_as(
                token,
                identity(1).with_expires_at(expires_at),
                CachePolicy::MaxAge(SECONDS(100)),
            )
        });
        let options = options(&json!({ "min_backoff": "9s", "max_backoff": "60s" }));
        let cache = cached(&fake, &options, time);
        drop(cache.exchange_client_credentials(ctx(), request()).await);

        // Reuse ends at 70s; the refresh point is at 52.5s.
        tokio::time::advance(SECONDS(60)).await;
        drop(cache.exchange_client_credentials(ctx(), request()).await);
        settle().await;
        assert_eq!(fake.mock.exchange_call_count(), 2, "one background load");
        let stored = cache.exchange_client_credentials(ctx(), request()).await;
        let expected = if distinct { 2 } else { 1 };
        assert!(token(stored) == expected, "the new result is stored");

        // 10s left: the next window (75% = 7.5s) is floored at min_backoff (9s).
        tokio::time::advance(SECONDS(8)).await;
        drop(cache.exchange_client_credentials(ctx(), request()).await);
        settle().await;
        assert_eq!(fake.mock.exchange_call_count(), 2, "not before min_backoff");
        tokio::time::advance(SECONDS(1)).await;
        drop(cache.exchange_client_credentials(ctx(), request()).await);
        settle().await;
        assert_eq!(
            fake.mock.exchange_call_count(),
            3,
            "the next attempt after min_backoff"
        );
    }
}

/// No progress is not failure backoff: a `fresh` call and a conditional call
/// right after it still reach the resolver.
#[tokio::test(start_paused = true)]
async fn no_progress_suppresses_no_other_call() {
    let (fake, time) = (Fake::new(), TestTime::start());
    answering(&fake, time, |n, _, expires_at| {
        let token = if n == 1 { 1 } else { n };
        issued_as(
            token,
            identity(1).with_expires_at(expires_at),
            CachePolicy::MaxAge(SECONDS(100)),
        )
    });
    let options = options(&json!({ "min_backoff": "9s", "max_backoff": "60s" }));
    let cache = cached(&fake, &options, time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    tokio::time::advance(SECONDS(60)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    settle().await;
    assert_eq!(
        fake.mock.exchange_call_count(),
        2,
        "a background load without progress"
    );

    let conditional = cache
        .exchange_client_credentials(ctx(), replacing("tok-1"))
        .await;
    assert!(
        token(conditional) == 2,
        "a conditional call reaches the resolver"
    );
    let forced = cache
        .exchange_client_credentials(ctx(), request().with_fresh(true))
        .await;
    assert!(token(forced) == 3, "a fresh call reaches the resolver");
    assert_eq!(fake.mock.exchange_call_count(), 4);
}

// ------------------------------------------------- background failures

/// A `Rejected` on a background load retires the entry.
#[tokio::test(start_paused = true)]
async fn a_rejection_on_a_background_load_retires_the_entry() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    fake.mock
        .exchange_returns(Ok(ClientCredentialsOutcome::Rejected(Rejection::new(
            RejectionReason::InvalidClient,
        ))));
    tokio::time::advance(SECONDS(230)).await;
    let during = cache.exchange_client_credentials(ctx(), request()).await;
    assert!(
        token(during) == 1,
        "the entry serves until the load settles"
    );
    settle().await;

    let after = cache.exchange_client_credentials(ctx(), request()).await;
    assert!(
        matches!(after, Ok(ClientCredentialsOutcome::Rejected(_))),
        "the entry is retired and the rejection repeated"
    );
    assert_eq!(fake.mock.exchange_call_count(), 2);
}

/// A conditional caller that joined a background load which fails gets the
/// error, never the old entry; an ordinary caller gets the entry.
#[tokio::test(start_paused = true)]
async fn a_conditional_caller_never_gets_the_old_entry_on_an_error() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    fake.mock
        .exchange_returns(Err(CanonicalError::service_unavailable().create()));
    fake.hold_plain();
    tokio::time::advance(SECONDS(230)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    settle().await;

    let conditional = spawn_exchange(&cache, replacing("tok-1")).await;
    fake.release(1);
    let conditional = conditional.await.unwrap();
    let ordinary = cache.exchange_client_credentials(ctx(), request()).await;

    assert!(
        unavailable(&conditional),
        "the conditional caller gets the error"
    );
    assert!(
        token(ordinary) == 1,
        "an ordinary caller gets the live entry"
    );
    assert_eq!(
        fake.mock.exchange_call_count(),
        2,
        "the conditional caller joined"
    );
}

/// A background load that completes after a newer forced rejection changes
/// nothing: the rejection stands.
#[tokio::test(start_paused = true)]
async fn a_late_background_completion_after_a_newer_rejection_is_fenced() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_exchange(|req| {
        if req.fresh {
            Ok(ClientCredentialsOutcome::Rejected(Rejection::new(
                RejectionReason::InvalidClient,
            )))
        } else {
            Ok(issued(
                if req.replace_if_token_sha256.is_some() {
                    2
                } else {
                    1
                },
                SECONDS(330),
            ))
        }
    });
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    tokio::time::advance(SECONDS(230)).await;
    fake.hold_plain();
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    settle().await;

    let forced = cache
        .exchange_client_credentials(ctx(), request().with_fresh(true))
        .await;
    assert!(matches!(forced, Ok(ClientCredentialsOutcome::Rejected(_))));
    fake.release(1);
    settle().await;

    let next = cache.exchange_client_credentials(ctx(), request()).await;
    assert!(
        matches!(next, Ok(ClientCredentialsOutcome::Rejected(_))),
        "the late background result was not stored"
    );
    assert_eq!(
        sent(&fake),
        vec![(false, None), (false, Some(1)), (true, None)]
    );
}

/// The no-progress delay is monotonic: a forward wall-clock jump that leaves
/// the entry reusable does not start the next background attempt early.
#[tokio::test(start_paused = true)]
async fn a_forward_wall_jump_never_shortens_the_no_progress_delay() {
    let (fake, time) = (Fake::new(), TestTime::start());
    // The same token, reusable for 100s, with no known expiry.
    fake.mock
        .on_exchange(|_| Ok(issued_as(1, identity(1), CachePolicy::MaxAge(SECONDS(100)))));
    let options = options(&json!({ "min_backoff": "80s", "max_backoff": "120s" }));
    let cache = cached(&fake, &options, time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    tokio::time::advance(SECONDS(80)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    settle().await;
    assert_eq!(
        fake.mock.exchange_call_count(),
        2,
        "a background load without progress"
    );

    time.jump(SECONDS(85));
    let hit = cache.exchange_client_credentials(ctx(), request()).await;
    settle().await;
    assert!(token(hit) == 1, "the entry is still reusable");
    assert_eq!(
        fake.mock.exchange_call_count(),
        2,
        "no background attempt before min_backoff"
    );
}

/// An entry stored without progress that expires before `min_backoff` ends
/// is a miss: the next ordinary call loads at once.
#[tokio::test(start_paused = true)]
async fn an_entry_expiring_inside_the_no_progress_delay_is_loaded_at_once() {
    let (fake, time) = (Fake::new(), TestTime::start());
    answering(&fake, time, |_, _, expires_at| {
        issued_as(
            1,
            identity(1).with_expires_at(expires_at),
            CachePolicy::MaxAge(SECONDS(100)),
        )
    });
    let options = options(&json!({ "min_backoff": "20s", "max_backoff": "60s" }));
    let cache = cached(&fake, &options, time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    tokio::time::advance(SECONDS(60)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    settle().await;
    assert_eq!(
        fake.mock.exchange_call_count(),
        2,
        "a background load without progress"
    );

    // Reuse ended at 70s, well inside the 20s delay.
    tokio::time::advance(SECONDS(11)).await;
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    assert_eq!(
        fake.mock.exchange_call_count(),
        3,
        "an ordinary load at once"
    );
}

/// After an outage, only ordinary callers can reuse the live token
/// during backoff. The caller requesting a replacement sees the outage.
#[tokio::test(start_paused = true)]
async fn an_outage_on_a_forced_or_conditional_load_keeps_the_entry_for_ordinary_callers() {
    for asking in [request().with_fresh(true), replacing("tok-1")] {
        let (fake, time) = (Fake::new(), TestTime::start());
        issuing(&fake, SECONDS(300));
        let cache = cached(&fake, &AuthNClientOptions::default(), time);
        drop(cache.exchange_client_credentials(ctx(), request()).await);
        fake.mock
            .exchange_returns(Err(CanonicalError::service_unavailable().create()));

        let asked = cache
            .exchange_client_credentials(ctx(), asking.clone())
            .await;
        let ordinary = cache.exchange_client_credentials(ctx(), request()).await;
        let again = cache.exchange_client_credentials(ctx(), asking).await;

        assert!(unavailable(&asked) && unavailable(&again));
        assert!(token(ordinary) == 1, "the credential is the expected one");
        assert_eq!(fake.mock.exchange_call_count(), 2, "one failed load");
        assert_eq!(held(&cache), (0, 0, 1), "one backoff window");
        assert!(
            cache.s2s.shared.lock().stores.entries.len() == 1,
            "the entry"
        );
    }
}

/// While the forced load runs the entry is not served, and any other failure
/// than an outage drops it for good.
#[tokio::test(start_paused = true)]
async fn an_entry_set_aside_is_not_served_and_does_not_survive_another_error() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    fake.mock
        .exchange_returns(Err(CanonicalError::internal("boom").create()));
    fake.hold();

    let forced = spawn_exchange(&cache, request().with_fresh(true)).await;
    let ordinary = spawn_exchange(&cache, request()).await;
    assert!(!ordinary.is_finished(), "the old entry is not served");
    fake.release(1);

    assert!(forced.await.unwrap().is_err());
    assert!(ordinary.await.unwrap().is_err());
    let later = cache.exchange_client_credentials(ctx(), request()).await;
    assert!(unavailable(&later), "nothing is served in the window");
    assert_eq!(fake.mock.exchange_call_count(), 2);
}

/// A full token store: the forced load's token replaces its entry.
#[tokio::test(start_paused = true)]
async fn a_forced_load_on_a_full_store_replaces_its_entry() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    let cache = cached(&fake, &options(&json!({ "max_entries": 1 })), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);

    let forced = cache
        .exchange_client_credentials(ctx(), request().with_fresh(true))
        .await;

    assert!(token(forced) == 2, "the credential is the expected one");
    assert_eq!(cache.s2s.shared.lock().stores.entries.len(), 1);
    assert_eq!(
        token(cache.exchange_client_credentials(ctx(), request()).await),
        2
    );
}

/// A load started before a poison recovery still answers its own callers, but
/// never settles the newer load of the same key nor stores its token.
#[tokio::test(start_paused = true)]
async fn a_load_pending_across_a_poison_recovery_is_fenced() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    fake.hold();
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));

    let before = spawn_exchange(&cache, request()).await;
    poison(&cache.s2s.shared.state);
    let after = spawn_exchange(&cache, request()).await;
    assert_eq!(
        fake.mock.exchange_call_count(),
        2,
        "a new load after the reset"
    );

    fake.release(1);
    let original = within(before).await.unwrap();
    assert_eq!(policy(&original), CachePolicy::NoStore);
    assert_eq!(token(original), 1, "the old load answers its caller");
    let joined = spawn_exchange(&cache, request()).await;
    assert_eq!(fake.mock.exchange_call_count(), 2, "joined the newer load");

    fake.release(1);
    assert_eq!(token(within(after).await.unwrap()), 2);
    assert_eq!(token(within(joined).await.unwrap()), 2);
    let cached_token = within(cache.exchange_client_credentials(ctx(), request())).await;
    assert_eq!(token(cached_token), 2, "the newer token was stored");
    assert_eq!(fake.mock.exchange_call_count(), 2);
}

/// HMAC setup failure is permanent. Fail locally with `Internal` on every call.
#[tokio::test(start_paused = true)]
async fn an_unkeyed_cache_fails_as_internal() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    let mut cache = cached(&fake, &AuthNClientOptions::default(), time);
    cache.s2s.mac = None;

    let outcome = cache.exchange_client_credentials(ctx(), request()).await;

    assert!(matches!(outcome, Err(CanonicalError::Internal { .. })));
    assert_eq!(fake.mock.exchange_call_count(), 0);
}

/// With the cache off nothing is keyed, and calls pass through.
#[tokio::test(start_paused = true)]
async fn a_disabled_cache_keys_nothing() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(300));
    let cache = cached(&fake, &options(&json!({ "max_ttl": "0s" })), time);

    assert!(cache.s2s.mac.is_none());
    assert_eq!(
        token(cache.exchange_client_credentials(ctx(), request()).await),
        1
    );
    assert_eq!(
        token(cache.exchange_client_credentials(ctx(), request()).await),
        2
    );
}

// ------------------------------------------------- separate bounds (review)

/// Exchanges per load limit: `max_entries = 1` and `max_in_flight = 2`.
fn tight() -> AuthNClientOptions {
    options(&json!({ "max_entries": 1, "max_in_flight": 2 }))
}

/// A background refresh whose entry another key's token evicted is still
/// joined by the next miss.
#[tokio::test(start_paused = true)]
async fn eviction_during_refresh_keeps_the_load_joinable() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = Arc::new(cached(&fake, &tight(), time));
    assert_eq!(
        token(cache.exchange_client_credentials(ctx(), request()).await),
        1
    );
    tokio::time::advance(SECONDS(230)).await;
    fake.hold_plain();
    assert_eq!(
        token(cache.exchange_client_credentials(ctx(), request()).await),
        1
    );
    settle().await;
    let other = ClientCredentialsRequest::new("other", "secret").with_fresh(true);
    assert_eq!(
        token(cache.exchange_client_credentials(ctx(), other).await),
        3
    );

    let joined = spawn_exchange(&cache, request()).await;

    assert_eq!(fake.mock.exchange_call_count(), 3, "joined the refresh");
    fake.release(1);
    assert_eq!(token(within(joined).await.unwrap()), 2);
}

/// A superseded load settling late never stores, so it cannot evict another
/// key's token either.
#[tokio::test(start_paused = true)]
async fn eviction_does_not_let_an_older_load_displace_an_unrelated_token() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = Arc::new(cached(&fake, &tight(), time));
    fake.hold_plain();
    let old = spawn_exchange(&cache, request()).await;
    let forced = cache
        .exchange_client_credentials(ctx(), request().with_fresh(true))
        .await;
    assert_eq!(token(forced), 2);
    let other = || ClientCredentialsRequest::new("other", "secret");
    let fresh_other = cache
        .exchange_client_credentials(ctx(), other().with_fresh(true))
        .await;
    assert_eq!(token(fresh_other), 3);

    fake.release(2);
    assert_eq!(token(within(old).await.unwrap()), 1);

    assert_eq!(
        token(cache.exchange_client_credentials(ctx(), other()).await),
        3
    );
    assert_eq!(fake.mock.exchange_call_count(), 3);
}

/// A forced or conditional call refused at the load limit leaves the entry
/// in service.
#[tokio::test(start_paused = true)]
async fn refusal_at_the_load_limit_does_not_remove_a_live_entry() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = Arc::new(cached(
        &fake,
        &options(&json!({ "max_entries": 1, "max_in_flight": 1 })),
        time,
    ));
    assert_eq!(
        token(cache.exchange_client_credentials(ctx(), request()).await),
        1
    );
    fake.hold();
    let held = spawn_exchange(&cache, ClientCredentialsRequest::new("other", "secret")).await;
    for req in [request().with_fresh(true), replacing("tok-1")] {
        assert!(unavailable(
            &cache.exchange_client_credentials(ctx(), req).await
        ));
        assert_eq!(
            token(cache.exchange_client_credentials(ctx(), request()).await),
            1
        );
    }
    fake.release(1);
    assert_eq!(token(within(held).await.unwrap()), 2);
}

/// "No progress" compares the refresh with the token and deadline it was
/// launched to replace, even after its entry was evicted: the next refresh
/// still waits `min_backoff`.
#[tokio::test(start_paused = true)]
async fn a_refresh_that_lost_its_entry_still_delays_a_repeat_of_the_same_token() {
    let (fake, time) = (Fake::new(), TestTime::start());
    let end = time.wall_in(SECONDS(100));
    fake.mock.on_exchange(move |req| {
        if req.client_id == "other" {
            return Ok(issued(2, SECONDS(330)));
        }
        Ok(issued_as(
            1,
            identity(1).with_expires_at(end),
            CachePolicy::MaxAge(SECONDS(100)),
        ))
    });
    let cache = cached(
        &fake,
        &options(&json!({ "max_entries": 1, "max_in_flight": 2, "min_backoff": "9s" })),
        time,
    );
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    tokio::time::advance(SECONDS(60)).await;
    fake.hold_plain();
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    settle().await;
    let other = ClientCredentialsRequest::new("other", "secret").with_fresh(true);
    assert_eq!(
        token(cache.exchange_client_credentials(ctx(), other).await),
        2
    );
    fake.release(1);
    settle().await;
    tokio::time::advance(SECONDS(8)).await;

    assert_eq!(
        token(cache.exchange_client_credentials(ctx(), request()).await),
        1
    );
    settle().await;
    assert_eq!(
        fake.mock.exchange_call_count(),
        3,
        "the minimum refresh delay still applies"
    );
}

/// Superseded loads hold their places until they complete: one key cannot
/// pile up more than `max_in_flight` loads.
#[tokio::test(start_paused = true)]
async fn superseded_loads_count_against_the_load_limit_until_they_complete() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_exchange(|req| {
        if req.fresh {
            Ok(issued_as(2, identity(1), CachePolicy::NoStore))
        } else {
            Ok(issued(1, SECONDS(330)))
        }
    });
    let cache = Arc::new(cached(
        &fake,
        &options(&json!({ "max_entries": 1, "max_in_flight": 3 })),
        time,
    ));
    fake.hold_plain();
    let mut tasks = Vec::new();
    for _ in 0..2 {
        tasks.push(spawn_exchange(&cache, request()).await);
        let forced = cache
            .exchange_client_credentials(ctx(), request().with_fresh(true))
            .await;
        assert_eq!(token(forced), 2);
    }
    tasks.push(spawn_exchange(&cache, request()).await);

    let refused = cache
        .exchange_client_credentials(ctx(), request().with_fresh(true))
        .await;
    assert!(unavailable(&refused), "three plain loads fill the limit");
    let same = spawn_exchange(&cache, request()).await;
    assert_eq!(fake.mock.exchange_call_count(), 5, "joined the newest");
    fake.release(3);
    for task in tasks {
        assert_eq!(token(within(task).await.unwrap()), 1);
    }
    assert_eq!(token(within(same).await.unwrap()), 1);
}

/// Evicting tokens never forgets an open backoff window.
#[tokio::test(start_paused = true)]
async fn eviction_of_stored_tokens_does_not_forget_a_recent_failure() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_exchange(|req| {
        if req.client_id == "svc" {
            Err(CanonicalError::service_unavailable().create())
        } else {
            Ok(issued(2, SECONDS(330)))
        }
    });
    let cache = cached(
        &fake,
        &options(&json!({ "max_entries": 1, "max_in_flight": 1 })),
        time,
    );
    assert!(unavailable(
        &cache.exchange_client_credentials(ctx(), request()).await
    ));
    for n in 0..10 {
        let other = ClientCredentialsRequest::new(format!("other-{n}"), "secret");
        assert_eq!(
            token(cache.exchange_client_credentials(ctx(), other).await),
            2
        );
    }
    for req in [request(), request().with_fresh(true), replacing("tok-1")] {
        assert!(unavailable(
            &cache.exchange_client_credentials(ctx(), req).await
        ));
    }
    assert_eq!(fake.mock.exchange_call_count(), 11);
}

/// A conditional hit marks its token as recently used.
#[tokio::test(start_paused = true)]
async fn a_conditional_hit_promotes_the_live_token() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = cached(&fake, &options(&json!({ "max_entries": 2 })), time);
    let other = || ClientCredentialsRequest::new("other", "secret");
    for req in [
        request(),
        other(),
        replacing("tok-0"),
        ClientCredentialsRequest::new("third", "secret"),
        request(),
    ] {
        assert!(cache.exchange_client_credentials(ctx(), req).await.is_ok());
    }
    assert_eq!(fake.mock.exchange_call_count(), 3);
    assert_eq!(
        token(cache.exchange_client_credentials(ctx(), other()).await),
        4
    );
}

/// Open windows are never evicted: a flood of failing keys past
/// `max_backoffs` is refused locally, and no exchange of the first key (fresh
/// and conditional included) reaches the resolver inside its window.
#[tokio::test(start_paused = true)]
async fn a_failure_flood_never_shortens_an_open_backoff_window() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock
        .on_exchange(|_| Err(CanonicalError::service_unavailable().create()));
    let cache = cached(&fake, &AuthNClientOptions::default(), time);
    assert!(unavailable(
        &cache.exchange_client_credentials(ctx(), request()).await
    ));
    for n in 0..2048 {
        let other = ClientCredentialsRequest::new(format!("other-{n}"), "secret");
        assert!(unavailable(
            &cache.exchange_client_credentials(ctx(), other).await
        ));
    }
    let before = fake.mock.exchange_call_count();
    assert_eq!(
        before, 1024,
        "one exchange per window `max_backoffs` allows"
    );
    for req in [request().with_fresh(true), replacing("tok-1"), request()] {
        assert!(unavailable(
            &cache.exchange_client_credentials(ctx(), req).await
        ));
    }
    assert_eq!(fake.mock.exchange_call_count(), before);

    tokio::time::advance(SECONDS(2)).await;
    assert!(unavailable(
        &cache.exchange_client_credentials(ctx(), request()).await
    ));
    assert_eq!(
        fake.mock.exchange_call_count(),
        before + 1,
        "its window closed"
    );
}

/// Windows that end together close a fixed number per call (the caller's
/// own and the oldest), and admission still finds room after one.
#[tokio::test(start_paused = true)]
async fn windows_ending_together_close_a_few_per_call() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_exchange(|req| {
        if req.client_id == "svc" {
            Ok(issued(1, SECONDS(330)))
        } else {
            Err(CanonicalError::service_unavailable().create())
        }
    });
    let cache = cached(&fake, &options(&json!({ "max_backoffs": 4 })), time);
    for n in 0..4 {
        let failing = ClientCredentialsRequest::new(format!("failing-{n}"), "secret");
        assert!(unavailable(
            &cache.exchange_client_credentials(ctx(), failing).await
        ));
    }
    assert_eq!(held(&cache), (0, 0, 4));
    tokio::time::advance(SECONDS(2)).await;

    assert_eq!(
        token(cache.exchange_client_credentials(ctx(), request()).await),
        1
    );
    assert_eq!(held(&cache), (0, 0, 3), "one window closed by this call");
    let again = ClientCredentialsRequest::new("failing-3", "secret");
    assert!(unavailable(
        &cache.exchange_client_credentials(ctx(), again).await
    ));
    assert_eq!(
        held(&cache),
        (0, 0, 2),
        "the caller's own and the oldest closed, one reopened"
    );
}

/// A delivery past the old delivering limit is still tracked: its expiry,
/// seen after a wall jump, retires its generation and backs the key off, so a
/// rewind cannot revive the token.
#[tokio::test(start_paused = true)]
async fn an_observed_expired_delivery_is_never_revived() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = cached(
        &fake,
        &options(&json!({ "max_entries": 2, "max_in_flight": 1 })),
        time,
    );
    let first = parked(cache.exchange_client_credentials(ctx(), request()));
    settle().await;
    let other = || ClientCredentialsRequest::new("other", "secret");
    let second = parked(cache.exchange_client_credentials(ctx(), other()));
    settle().await;
    assert_eq!(held(&cache), (0, 2, 0), "both deliveries are tracked");

    time.jump(SECONDS(331));
    assert!(unavailable(&second.await));
    time.rewind(SECONDS(331));

    let retry = cache.exchange_client_credentials(ctx(), other()).await;
    assert!(unavailable(&retry), "backed off, tok-2 not revived");
    assert_eq!(fake.mock.exchange_call_count(), 2);
    drop(first);
}

/// An expired delivery also retires its own generation when a forced load
/// holds it aside as a fallback, so the forced load's outage cannot restore
/// it after a rewind.
#[tokio::test(start_paused = true)]
async fn a_delivery_expiry_retires_the_same_generation_held_as_a_fallback() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_exchange(|req| {
        if req.fresh {
            Err(CanonicalError::service_unavailable().create())
        } else {
            Ok(issued(1, SECONDS(330)))
        }
    });
    let cache = Arc::new(cached(&fake, &AuthNClientOptions::default(), time));
    let parked_first = parked(cache.exchange_client_credentials(ctx(), request()));
    settle().await;
    fake.hold();
    let forced = spawn_exchange(&cache, request().with_fresh(true)).await;
    time.jump(SECONDS(331));
    assert!(unavailable(&parked_first.await));
    time.rewind(SECONDS(331));
    fake.release(1);
    assert!(unavailable(&forced.await.unwrap()));

    let retry = cache.exchange_client_credentials(ctx(), request()).await;

    assert!(unavailable(&retry), "no fallback already observed expired");
    assert_eq!(fake.mock.exchange_call_count(), 2);
}

/// Taking a delivery releases its place at once, in the caller: sequential
/// exchanges at the tightest limits never wait for a load task to run.
#[tokio::test(start_paused = true)]
async fn taking_a_delivery_releases_its_reservation_at_once() {
    let (fake, time) = (Fake::new(), TestTime::start());
    issuing(&fake, SECONDS(330));
    let cache = cached(
        &fake,
        &options(&json!({ "max_entries": 1, "max_in_flight": 1, "max_backoffs": 1 })),
        time,
    );
    for n in 0..4 {
        let req = ClientCredentialsRequest::new(format!("svc-{n}"), "secret");
        assert_eq!(
            token(cache.exchange_client_credentials(ctx(), req).await),
            n + 1
        );
        assert_eq!(held(&cache), (0, 0, 0));
    }
}

/// A superseded background failure reports whether the entry serves without
/// marking it recently used.
#[tokio::test(start_paused = true)]
async fn a_late_refresh_failure_does_not_change_the_eviction_order() {
    let (fake, time) = (Fake::new(), TestTime::start());
    fake.mock.on_exchange(|req| {
        if req.replace_if_token_sha256.is_some() {
            Err(CanonicalError::service_unavailable().create())
        } else {
            Ok(issued(1, SECONDS(330)))
        }
    });
    let cache = cached(&fake, &options(&json!({ "max_entries": 2 })), time);
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    tokio::time::advance(SECONDS(230)).await;
    fake.hold_plain();
    drop(cache.exchange_client_credentials(ctx(), request()).await);
    settle().await;
    let other = || ClientCredentialsRequest::new("other", "secret");
    for req in [request(), other()] {
        assert!(
            cache
                .exchange_client_credentials(ctx(), req.with_fresh(true))
                .await
                .is_ok()
        );
    }
    fake.release(2);
    settle().await;
    let third = ClientCredentialsRequest::new("third", "secret").with_fresh(true);
    assert!(
        cache
            .exchange_client_credentials(ctx(), third)
            .await
            .is_ok()
    );

    assert!(
        cache
            .exchange_client_credentials(ctx(), other())
            .await
            .is_ok()
    );
    assert_eq!(
        fake.mock.exchange_call_count(),
        5,
        "`other` was used after `svc`"
    );
}
