use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use authn_resolver_sdk::{
    CachePolicy, ClientCredentialsOutcome, ClientCredentialsRequest, ClientCredentialsResult,
    RejectionReason, WireSecret, WireSecurityContext,
};
use tokio::sync::Semaphore;
use toolkit_canonical_errors::CanonicalError;
use uuid::Uuid;

use super::*;

const HOUR: Duration = Duration::from_secs(3600);

/// A window with a fixed refresh point at 75% of the lifetime.
const FIXED: RefreshWindow = RefreshWindow {
    from: 0.75,
    to: 0.75,
};

fn cache(ttl: Duration) -> S2sTokenCache {
    S2sTokenCache::with_window(ttl, 10, FIXED)
}

fn request() -> ClientCredentialsRequest {
    ClientCredentialsRequest::new("svc", "secret")
}

fn issued(token: &str, valid_for: Duration) -> Loaded {
    let identity = WireSecurityContext::new(Uuid::from_u128(1), Uuid::from_u128(2), vec![]);
    Loaded::Issued(Issued {
        result: ClientCredentialsResult::new(identity, CachePolicy::NoStore)
            .with_access_token(token),
        valid_for,
    })
}

fn unavailable() -> CanonicalError {
    CanonicalError::service_unavailable()
        .with_detail("the identity provider is unavailable")
        .create()
}

type Script = Arc<std::sync::Mutex<Vec<Result<Loaded, CanonicalError>>>>;

/// A loader that counts its runs and answers with the next scripted result.
#[derive(Clone)]
struct Loader {
    runs: Arc<AtomicUsize>,
    /// Each run takes one permit before answering: lets a test hold a flight open.
    gate: Arc<Semaphore>,
    script: Script,
}

impl Loader {
    fn new(script: Vec<Result<Loaded, CanonicalError>>) -> Self {
        Self {
            runs: Arc::default(),
            gate: Arc::new(Semaphore::new(Semaphore::MAX_PERMITS)),
            script: Arc::new(std::sync::Mutex::new(script.into_iter().rev().collect())),
        }
    }

    fn held(script: Vec<Result<Loaded, CanonicalError>>) -> Self {
        Self {
            gate: Arc::new(Semaphore::new(0)),
            ..Self::new(script)
        }
    }

    fn release(&self) {
        self.gate.add_permits(1);
    }

    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }

    fn load(&self) -> impl Future<Output = Result<Loaded, CanonicalError>> + Send + 'static {
        let this = self.clone();
        async move {
            this.runs.fetch_add(1, Ordering::SeqCst);
            this.gate.acquire().await.expect("gate open").forget();
            this.script
                .lock()
                .expect("script")
                .pop()
                .expect("an unscripted load")
        }
    }
}

async fn call(
    cache: &S2sTokenCache,
    request: &ClientCredentialsRequest,
    loader: &Loader,
) -> Result<ClientCredentialsOutcome, CanonicalError> {
    cache
        .get(CacheKey::of(request), CallKind::of(request), || {
            loader.load()
        })
        .await
}

fn token(outcome: &ClientCredentialsOutcome) -> String {
    match outcome {
        ClientCredentialsOutcome::Issued(result) => result
            .access_token
            .as_ref()
            .expect("an access token")
            .expose_secret()
            .to_owned(),
        other => panic!("expected Issued, got {other:?}"),
    }
}

fn max_age(outcome: &ClientCredentialsOutcome) -> Option<Duration> {
    match outcome {
        ClientCredentialsOutcome::Issued(result) => match result.cache {
            CachePolicy::MaxAge(age) => Some(age),
            _ => None,
        },
        _ => None,
    }
}

#[tokio::test(start_paused = true)]
async fn a_plain_call_before_the_refresh_point_is_a_hit_with_the_remainder() {
    let cache = cache(HOUR);
    let loader = Loader::new(vec![Ok(issued("t1", HOUR))]);

    let first = call(&cache, &request(), &loader).await.unwrap();
    assert_eq!(max_age(&first), Some(HOUR));
    tokio::time::advance(Duration::from_secs(600)).await;
    let second = call(&cache, &request(), &loader).await.unwrap();

    assert!(token(&second) == "t1", "the credential is the expected one");
    assert_eq!(max_age(&second), Some(Duration::from_mins(50)));
    assert_eq!(loader.runs(), 1);
}

#[tokio::test(start_paused = true)]
async fn the_stored_lifetime_is_the_earlier_of_validity_and_ttl() {
    let cache = cache(Duration::from_secs(300));
    let loader = Loader::new(vec![
        Ok(issued("long", HOUR)),
        Ok(issued("short", Duration::from_secs(60))),
    ]);

    assert_eq!(
        max_age(&call(&cache, &request(), &loader).await.unwrap()),
        Some(Duration::from_secs(300)),
        "the ttl caps a long-lived token"
    );
    let forced = request().with_fresh(true);
    assert_eq!(
        max_age(&call(&cache, &forced, &loader).await.unwrap()),
        Some(Duration::from_secs(60)),
        "a token valid for less than the ttl is kept only while valid"
    );
}

#[tokio::test(start_paused = true)]
async fn a_zero_ttl_stores_nothing_and_answers_no_store() {
    let cache = cache(Duration::ZERO);
    let loader = Loader::new(vec![Ok(issued("t1", HOUR)), Ok(issued("t2", HOUR))]);

    let first = call(&cache, &request(), &loader).await.unwrap();
    let second = call(&cache, &request(), &loader).await.unwrap();

    assert_eq!(max_age(&first), None);
    assert!(token(&second) == "t2", "the credential is the expected one");
    assert_eq!(loader.runs(), 2);
}

#[tokio::test(start_paused = true)]
async fn past_the_refresh_point_concurrent_plain_calls_share_one_replacement() {
    let cache = cache(HOUR);
    let loader = Loader::new(vec![Ok(issued("t1", HOUR))]);
    call(&cache, &request(), &loader).await.unwrap();
    tokio::time::advance(HOUR.mul_f64(0.76)).await;

    let held = Loader::held(vec![Ok(issued("t2", HOUR))]);
    let plain = request();
    let (a, b) = tokio::join!(call(&cache, &plain, &held), async {
        tokio::task::yield_now().await;
        held.release();
        call(&cache, &request(), &held).await
    },);

    assert!(
        token(&a.unwrap()) == "t2",
        "the credential is the expected one"
    );
    assert!(
        token(&b.unwrap()) == "t2",
        "the credential is the expected one"
    );
    assert_eq!(held.runs(), 1, "one POST for both plain callers");
    let after = call(&cache, &request(), &loader).await.unwrap();
    assert!(token(&after) == "t2", "the replacement is stored");
    assert_eq!(max_age(&after), Some(HOUR));
}

#[tokio::test(start_paused = true)]
async fn a_failed_replacement_serves_the_live_entry_and_keeps_it() {
    let cache = cache(HOUR);
    let loader = Loader::new(vec![
        Ok(issued("t1", HOUR)),
        Err(unavailable()),
        Ok(issued("t2", HOUR)),
    ]);
    call(&cache, &request(), &loader).await.unwrap();
    tokio::time::advance(HOUR.mul_f64(0.8)).await;

    let during_outage = call(&cache, &request(), &loader).await.unwrap();
    assert!(
        token(&during_outage) == "t1",
        "the credential is the expected one"
    );
    assert_eq!(max_age(&during_outage), Some(HOUR.mul_f64(0.2)));

    let within_backoff = call(&cache, &request(), &loader).await.unwrap();
    assert!(
        token(&within_backoff) == "t1",
        "served without a new issuance"
    );
    assert_eq!(loader.runs(), 2);

    tokio::time::advance(REFRESH_RETRY_BACKOFF).await;
    let recovered = call(&cache, &request(), &loader).await.unwrap();
    assert!(
        token(&recovered) == "t2",
        "after the backoff a plain call issues again"
    );
    assert_eq!(loader.runs(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_failed_issuance_without_a_live_entry_is_the_error() {
    let cache = cache(HOUR);
    let loader = Loader::new(vec![Err(unavailable())]);

    let error = call(&cache, &request(), &loader).await.unwrap_err();

    assert!(matches!(error, CanonicalError::ServiceUnavailable { .. }));
}

#[tokio::test(start_paused = true)]
async fn a_forced_call_never_completes_from_the_entry() {
    let cache = cache(HOUR);
    let loader = Loader::new(vec![Ok(issued("t1", HOUR)), Ok(issued("t2", HOUR))]);
    call(&cache, &request(), &loader).await.unwrap();

    let forced = call(&cache, &request().with_fresh(true), &loader)
        .await
        .unwrap();

    assert!(token(&forced) == "t2", "the credential is the expected one");
    assert!(
        token(&call(&cache, &request(), &loader).await.unwrap()) == "t2",
        "the forced result replaces the entry"
    );
}

#[tokio::test(start_paused = true)]
async fn concurrent_forced_calls_share_one_issuance_and_its_failure() {
    let cache = cache(HOUR);
    let held = Loader::held(vec![Err(unavailable())]);
    let forced = request().with_fresh(true);

    let (a, b) = tokio::join!(call(&cache, &forced, &held), async {
        tokio::task::yield_now().await;
        held.release();
        call(&cache, &forced, &held).await
    });

    assert!(a.is_err() && b.is_err());
    assert_eq!(held.runs(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_conditional_call_gets_a_differing_entry_without_issuing() {
    let cache = cache(HOUR);
    let loader = Loader::new(vec![Ok(issued("t1", HOUR))]);
    call(&cache, &request(), &loader).await.unwrap();

    let conditional = request().after_rejection(WireSecret::from("older"));
    let outcome = call(&cache, &conditional, &loader).await.unwrap();

    assert!(
        token(&outcome) == "t1",
        "the credential is the expected one"
    );
    assert_eq!(loader.runs(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_conditional_call_with_the_stored_token_issues_a_replacement() {
    let cache = cache(HOUR);
    let loader = Loader::new(vec![Ok(issued("t1", HOUR)), Ok(issued("t2", HOUR))]);
    call(&cache, &request(), &loader).await.unwrap();

    let conditional = request().after_rejection(WireSecret::from("t1"));
    let outcome = call(&cache, &conditional, &loader).await.unwrap();

    assert!(
        token(&outcome) == "t2",
        "the credential is the expected one"
    );
    assert!(
        token(&call(&cache, &request(), &loader).await.unwrap()) == "t2",
        "the credential is the expected one"
    );
}

#[tokio::test(start_paused = true)]
async fn a_forced_failure_removes_the_entry_it_replaced() {
    let cache = cache(HOUR);
    let loader = Loader::new(vec![
        Ok(issued("t1", HOUR)),
        Err(unavailable()),
        Ok(issued("t2", HOUR)),
    ]);
    call(&cache, &request(), &loader).await.unwrap();

    call(&cache, &request().with_fresh(true), &loader)
        .await
        .unwrap_err();
    let next = call(&cache, &request(), &loader).await.unwrap();

    assert!(token(&next) == "t2", "the old entry was not served again");
}

#[tokio::test(start_paused = true)]
async fn a_rejection_removes_the_replaced_entry_and_is_answered() {
    let cache = cache(HOUR);
    let loader = Loader::new(vec![
        Ok(issued("t1", HOUR)),
        Ok(Loaded::Rejected(RejectionReason::InvalidClient)),
        Ok(issued("t2", HOUR)),
    ]);
    call(&cache, &request(), &loader).await.unwrap();

    let rejected = call(&cache, &request().with_fresh(true), &loader)
        .await
        .unwrap();
    let next = call(&cache, &request(), &loader).await.unwrap();

    assert!(matches!(
        rejected,
        ClientCredentialsOutcome::Rejected(rejection) if rejection.reason == RejectionReason::InvalidClient
    ));
    assert!(token(&next) == "t2", "the credential is the expected one");
}

#[tokio::test(start_paused = true)]
async fn a_late_failure_never_removes_a_newer_entry() {
    let cache = cache(HOUR);
    let key = CacheKey::of(&request());
    let loader = Loader::new(vec![Ok(issued("t1", HOUR)), Ok(issued("t2", HOUR))]);
    call(&cache, &request(), &loader).await.unwrap();

    // A forced issuance that replaces t1 fails only after t1 was replaced
    // by t2: it must leave t2 alone.
    let replaced = {
        let state = cache.inner.lock();
        state
            .slots
            .get(&key)
            .and_then(|slot| slot.entry.as_ref().map(|entry| entry.seq))
    };
    call(&cache, &request().with_fresh(true), &loader)
        .await
        .unwrap();
    let flight = Flight {
        id: u64::MAX,
        forced: AtomicBool::new(true),
        outcome: watch::channel(None).1,
    };
    cache
        .inner
        .complete(&key, &flight, replaced, Err(unavailable()));

    assert!(
        token(&call(&cache, &request(), &loader).await.unwrap()) == "t2",
        "the credential is the expected one"
    );
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_caller_does_not_cancel_the_shared_issuance() {
    let cache = cache(HOUR);
    let held = Loader::held(vec![Ok(issued("t1", HOUR))]);

    let cancelled =
        tokio::time::timeout(Duration::from_millis(10), call(&cache, &request(), &held)).await;
    assert!(cancelled.is_err(), "the first caller gave up");
    held.release();
    let outcome = call(&cache, &request(), &held).await.unwrap();

    assert!(
        token(&outcome) == "t1",
        "the credential is the expected one"
    );
    assert_eq!(
        held.runs(),
        1,
        "the second caller joined the running issuance"
    );
}

#[tokio::test(start_paused = true)]
async fn different_secrets_are_different_keys() {
    let cache = cache(HOUR);
    let loader = Loader::new(vec![Ok(issued("t1", HOUR)), Ok(issued("t2", HOUR))]);
    call(&cache, &request(), &loader).await.unwrap();

    let other = ClientCredentialsRequest::new("svc", "rotated");
    let outcome = call(&cache, &other, &loader).await.unwrap();

    assert!(
        token(&outcome) == "t2",
        "the credential is the expected one"
    );
}

#[test]
fn the_refresh_point_lies_inside_the_window() {
    for seq in 0..200 {
        let point = RefreshWindow::DEFAULT.point(HOUR, seq);
        assert!(
            point >= HOUR.mul_f64(0.70) && point <= HOUR.mul_f64(0.80),
            "{point:?}"
        );
    }
}

/// A wall clock the test moves by hand.
#[derive(Clone)]
struct TestWall(Arc<std::sync::atomic::AtomicI64>);

impl TestWall {
    fn new() -> Self {
        Self(Arc::new(std::sync::atomic::AtomicI64::new(1_000_000)))
    }

    fn now(&self) -> time::UtcDateTime {
        time::UtcDateTime::from_unix_timestamp(self.0.load(Ordering::SeqCst)).expect("in range")
    }

    fn advance(&self, by: Duration) {
        self.0.fetch_add(
            i64::try_from(by.as_secs()).expect("small"),
            Ordering::SeqCst,
        );
    }

    fn clock(&self) -> WallClock {
        let this = self.clone();
        Arc::new(move || this.now())
    }
}

fn cache_on(wall: &TestWall, ttl: Duration, max_entries: usize) -> S2sTokenCache {
    S2sTokenCache::with_clock(ttl, max_entries, FIXED, wall.clock())
}

/// A token valid for `valid_for` from the test wall's current time.
fn expiring(token: &str, valid_for: Duration, wall: &TestWall) -> Loaded {
    let identity = WireSecurityContext::new(Uuid::from_u128(1), Uuid::from_u128(2), vec![])
        .with_expires_at(wall.now() + valid_for);
    Loaded::Issued(Issued {
        result: ClientCredentialsResult::new(identity, CachePolicy::NoStore)
            .with_access_token(token),
        valid_for,
    })
}

#[tokio::test(start_paused = true)]
async fn a_token_expired_before_delivery_is_never_issued_stored_or_not() {
    for ttl in [HOUR, Duration::ZERO] {
        let wall = TestWall::new();
        let cache = cache_on(&wall, ttl, 10);
        let token = expiring("t1", Duration::from_secs(10), &wall);
        // The waiter resumes only after the credential's expiry.
        let late = wall.clone();
        let outcome = cache
            .get(
                CacheKey::of(&request()),
                CallKind::Plain,
                move || async move {
                    late.advance(Duration::from_secs(60));
                    Ok(token)
                },
            )
            .await;

        assert!(
            matches!(outcome, Err(CanonicalError::ServiceUnavailable { .. })),
            "ttl {ttl:?}: {outcome:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_forward_wall_clock_correction_ends_a_stored_entry() {
    let wall = TestWall::new();
    let cache = cache_on(&wall, HOUR, 10);
    let first = expiring("t1", Duration::from_secs(600), &wall);
    let loader = Loader::new(vec![Ok(first)]);
    call(&cache, &request(), &loader).await.unwrap();

    wall.advance(Duration::from_secs(601));
    let replacement = Loader::new(vec![Ok(expiring("t2", HOUR, &wall))]);
    let outcome = call(&cache, &request(), &replacement).await.unwrap();

    assert!(token(&outcome) == "t2", "the expired entry is not served");
    assert_eq!(replacement.runs(), 1);
}

#[tokio::test(start_paused = true)]
async fn max_age_is_bounded_by_the_wall_clock_expiry() {
    let wall = TestWall::new();
    let cache = cache_on(&wall, HOUR, 10);
    let loader = Loader::new(vec![Ok(expiring("t1", Duration::from_secs(600), &wall))]);
    call(&cache, &request(), &loader).await.unwrap();

    wall.advance(Duration::from_secs(500));
    let hit = call(&cache, &request(), &loader).await.unwrap();

    assert_eq!(max_age(&hit), Some(Duration::from_secs(100)));
}

#[tokio::test(start_paused = true)]
async fn concurrent_distinct_keys_never_leave_more_than_max_entries() {
    let cache = S2sTokenCache::with_window(HOUR, 1, FIXED);
    let a = ClientCredentialsRequest::new("svc-a", "secret");
    let b = ClientCredentialsRequest::new("svc-b", "secret");
    let held_a = Loader::held(vec![Ok(issued("ta", HOUR))]);
    let held_b = Loader::held(vec![Ok(issued("tb", HOUR))]);

    let (ra, rb, ()) = tokio::join!(
        call(&cache, &a, &held_a),
        call(&cache, &b, &held_b),
        async {
            tokio::task::yield_now().await;
            held_a.release();
            held_b.release();
        }
    );
    ra.unwrap();
    rb.unwrap();

    let stored = {
        let state = cache.inner.lock();
        state
            .slots
            .values()
            .filter(|slot| slot.entry.is_some())
            .count()
    };
    assert_eq!(stored, 1);
}

#[tokio::test(start_paused = true)]
async fn a_panicking_issuance_is_internal_and_the_next_call_issues_again() {
    let cache = cache(HOUR);
    let panicked = cache
        .get(CacheKey::of(&request()), CallKind::Plain, || async {
            panic!("loader failure");
        })
        .await;
    assert!(
        matches!(panicked, Err(CanonicalError::Internal { .. })),
        "{panicked:?}"
    );

    let loader = Loader::new(vec![Ok(issued("t1", HOUR))]);
    let outcome = call(&cache, &request(), &loader).await.unwrap();

    assert!(
        token(&outcome) == "t1",
        "the credential is the expected one"
    );
    assert_eq!(loader.runs(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_already_expired_replacement_never_displaces_the_live_entry() {
    let wall = TestWall::new();
    let cache = cache_on(&wall, HOUR, 10);
    let first = Loader::new(vec![Ok(expiring("t1", HOUR, &wall))]);
    call(&cache, &request(), &first).await.unwrap();
    tokio::time::advance(Duration::from_secs(2800)).await;
    wall.advance(Duration::from_secs(2800));

    // The replacement's one-second credential lapses before it is committed.
    let lapsing = expiring("t2", Duration::from_secs(1), &wall);
    let late = wall.clone();
    let outcome = cache
        .get(
            CacheKey::of(&request()),
            CallKind::Plain,
            move || async move {
                late.advance(Duration::from_secs(2));
                Ok(lapsing)
            },
        )
        .await
        .unwrap();

    assert!(
        token(&outcome) == "t1",
        "the plain caller gets the live entry"
    );
    let unused = Loader::new(vec![]);
    let next = call(&cache, &request(), &unused).await.unwrap();
    assert!(token(&next) == "t1", "the live entry is still stored");
    assert_eq!(unused.runs(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_miss_for_other_credentials_never_displaces_a_stored_token() {
    let cache = S2sTokenCache::with_window(HOUR, 1, FIXED);
    let a = Loader::new(vec![Ok(issued("ta", HOUR))]);
    call(&cache, &request(), &a).await.unwrap();

    let other = ClientCredentialsRequest::new("svc-b", "secret");
    let b = Loader::new(vec![Ok(Loaded::Rejected(RejectionReason::InvalidClient))]);
    let rejected = call(&cache, &other, &b).await.unwrap();
    assert!(matches!(rejected, ClientCredentialsOutcome::Rejected(_)));

    let again = call(&cache, &request(), &a).await.unwrap();
    assert!(token(&again) == "ta", "the credential is the expected one");
    assert_eq!(a.runs(), 1, "served without another issuance");
}

#[tokio::test(start_paused = true)]
async fn repeated_failed_refreshes_are_bounded_by_the_backoff() {
    let cache = cache(HOUR);
    let loader = Loader::new(
        std::iter::once(Ok(issued("t1", HOUR)))
            .chain(
                std::iter::repeat_with(|| Err(CanonicalError::internal("unusable").create()))
                    .take(3),
            )
            .collect(),
    );
    call(&cache, &request(), &loader).await.unwrap();
    tokio::time::advance(HOUR.mul_f64(0.8)).await;

    for _ in 0..20 {
        let served = call(&cache, &request(), &loader).await.unwrap();
        assert!(token(&served) == "t1", "the credential is the expected one");
    }
    assert_eq!(loader.runs(), 2, "one replacement attempt per backoff");

    tokio::time::advance(REFRESH_RETRY_BACKOFF).await;
    for _ in 0..20 {
        call(&cache, &request(), &loader).await.unwrap();
    }
    assert_eq!(loader.runs(), 3);

    // A forced call is never held off.
    let forced = ClientCredentialsRequest::new("svc", "secret").with_fresh(true);
    assert!(call(&cache, &forced, &loader).await.is_err());
    assert_eq!(loader.runs(), 4);
}

#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn eviction_logs_carry_no_credential_or_fingerprint() {
    let cache = S2sTokenCache::with_window(HOUR, 1, FIXED);
    let first = ClientCredentialsRequest::new("client-SENTINEL-a", "secret-SENTINEL-a");
    let second = ClientCredentialsRequest::new("client-SENTINEL-b", "secret-SENTINEL-b");
    let loader = Loader::new(vec![
        Ok(issued("token-SENTINEL-a", HOUR)),
        Ok(issued("token-SENTINEL-b", HOUR)),
    ]);

    call(&cache, &first, &loader).await.unwrap();
    call(&cache, &second, &loader).await.unwrap();

    assert!(logs_contain("evicting least-recently-used entry"));
    assert!(!logs_contain("SENTINEL"));
    for request in [&first, &second] {
        let digest = toolkit_security::crypto::hash::Sha256::digest(
            request.client_secret.expose_secret().as_bytes(),
        );
        let hex = digest.iter().fold(String::new(), |mut hex, byte| {
            use std::fmt::Write as _;
            write!(hex, "{byte:02x}").expect("writes to a String");
            hex
        });
        assert!(!logs_contain(&hex));
        assert!(!logs_contain(&hex.to_uppercase()));
    }
}

/// A plain waiter that resumes only after the token its issuance delivered has
/// expired: it falls back to the entry that token replaced only while nothing
/// has changed the slot since.
async fn delayed_waiter_after(
    invalidate: bool,
) -> Result<ClientCredentialsOutcome, CanonicalError> {
    let wall = TestWall::new();
    let cache = cache_on(&wall, HOUR, 10);
    let first = Loader::new(vec![Ok(expiring("t1", HOUR, &wall))]);
    call(&cache, &request(), &first).await.unwrap();
    tokio::time::advance(Duration::from_secs(2800)).await;
    wall.advance(Duration::from_secs(2800));

    let held = Loader::held(vec![Ok(expiring("t2", Duration::from_secs(100), &wall))]);
    let plain = request();
    let mut waiter = Box::pin(call(&cache, &plain, &held));
    // Poll once: the waiter starts the issuance, then is not polled again.
    assert!(
        tokio::time::timeout(Duration::ZERO, &mut waiter)
            .await
            .is_err()
    );
    held.release();
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }

    if invalidate {
        let forced = request().with_fresh(true);
        let rejecting = Loader::new(vec![Ok(Loaded::Rejected(RejectionReason::InvalidClient))]);
        let outcome = call(&cache, &forced, &rejecting).await.unwrap();
        assert!(matches!(outcome, ClientCredentialsOutcome::Rejected(_)));
    }
    wall.advance(Duration::from_secs(200));
    waiter.await
}

#[tokio::test(start_paused = true)]
async fn a_delayed_waiter_falls_back_to_the_replaced_entry_that_still_holds() {
    let outcome = delayed_waiter_after(false).await.unwrap();
    assert!(
        token(&outcome) == "t1",
        "the credential is the expected one"
    );
}

#[tokio::test(start_paused = true)]
async fn a_delayed_waiter_never_falls_back_past_a_later_rejection() {
    let outcome = delayed_waiter_after(true).await;
    assert!(
        matches!(outcome, Err(CanonicalError::ServiceUnavailable { .. })),
        "{outcome:?}"
    );
}
