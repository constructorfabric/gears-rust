use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use authn_resolver_sdk::{
    CachePolicy, ClientCredentialsOutcome, ClientCredentialsRequest, ClientCredentialsResult,
    RejectionReason, WireSecurityContext,
};
use secrecy::SecretString;
use tokio::sync::Semaphore;
use toolkit_canonical_errors::CanonicalError;
use uuid::Uuid;

use super::*;

const HOUR: Duration = Duration::from_secs(3600);

fn cache(ttl: Duration) -> S2sTokenCache {
    S2sTokenCache::new(ttl, 10)
}

/// `request()` asking to replace `token` (compare-and-refresh).
fn replacing(token: &str) -> ClientCredentialsRequest {
    request().replacing(&SecretString::from(token.to_owned()))
}

fn request() -> ClientCredentialsRequest {
    ClientCredentialsRequest::new("svc", "secret")
}

fn issued(token: &str, valid_for: Duration) -> Loaded {
    let identity = WireSecurityContext::new(Uuid::from_u128(1), Uuid::from_u128(2), vec![]);
    Loaded::Issued(Issued {
        result: ClientCredentialsResult::new(identity, CachePolicy::NoStore)
            .with_access_token(token),
        valid_until: Instant::now() + valid_for,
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
    /// When the script was written: a scripted validity counts from the load
    /// that answers it, as if the token were validated then.
    written: Instant,
    runs: Arc<AtomicUsize>,
    /// Each run takes one permit before answering: lets a test hold a flight open.
    gate: Arc<Semaphore>,
    script: Script,
}

impl Loader {
    fn new(script: Vec<Result<Loaded, CanonicalError>>) -> Self {
        Self {
            written: Instant::now(),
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
            let answer = this
                .script
                .lock()
                .expect("script")
                .pop()
                .expect("an unscripted load");
            match answer {
                Ok(Loaded::Issued(mut issued)) => {
                    issued.valid_until += Instant::now() - this.written;
                    Ok(Loaded::Issued(issued))
                }
                other => other,
            }
        }
    }
}

async fn call(
    cache: &S2sTokenCache,
    request: &ClientCredentialsRequest,
    loader: &Loader,
) -> Result<ClientCredentialsOutcome, CanonicalError> {
    cache.get(request, || loader.load()).await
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
async fn a_plain_call_is_a_hit_with_the_remainder() {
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
async fn a_plain_call_is_a_hit_for_any_live_entry() {
    let cache = cache(HOUR);
    let loader = Loader::new(vec![Ok(issued("t1", HOUR))]);
    call(&cache, &request(), &loader).await.unwrap();
    // No refresh point: renewal ahead of expiry is the SDK's job.
    tokio::time::advance(Duration::from_secs(3599)).await;

    let late = call(&cache, &request(), &loader).await.unwrap();

    assert!(
        token(&late) == "t1",
        "a live entry is served to a plain call"
    );
    assert_eq!(max_age(&late), Some(Duration::from_secs(1)));
    assert_eq!(
        loader.runs(),
        1,
        "no issuance for a plain call with a live entry"
    );
}

#[tokio::test(start_paused = true)]
async fn concurrent_callers_replacing_the_stored_token_share_one_issuance() {
    let cache = cache(HOUR);
    let first = Loader::new(vec![Ok(issued("t1", HOUR))]);
    call(&cache, &request(), &first).await.unwrap();

    let held = Loader::held(vec![Ok(issued("t2", HOUR))]);
    let conditional = replacing("t1");
    let mut callers: Vec<_> = (0..5)
        .map(|_| Box::pin(call(&cache, &conditional, &held)))
        .collect();
    for caller in &mut callers {
        assert!(
            tokio::time::timeout(Duration::ZERO, caller).await.is_err(),
            "a caller replacing the stored token waits for the issuance"
        );
    }
    // A plain caller is served the live entry while the issuance is held.
    let plain = call(&cache, &request(), &held).await.unwrap();
    assert!(
        token(&plain) == "t1",
        "a plain call does not wait for the issuance"
    );
    held.release();

    for caller in callers {
        let outcome = caller.await.unwrap();
        assert!(token(&outcome) == "t2", "every caller gets the replacement");
    }
    assert_eq!(
        held.runs(),
        1,
        "one POST for every caller with the same digest"
    );
    let after = call(&cache, &request(), &held).await.unwrap();
    assert!(token(&after) == "t2", "the replacement is stored");
}

#[tokio::test(start_paused = true)]
async fn the_digest_takes_precedence_over_fresh() {
    let cache = cache(HOUR);
    let loader = Loader::new(vec![Ok(issued("t1", HOUR)), Ok(issued("t2", HOUR))]);
    call(&cache, &request(), &loader).await.unwrap();

    let other = call(&cache, &replacing("older").with_fresh(true), &loader)
        .await
        .unwrap();
    assert!(
        token(&other) == "t1",
        "a different digest gets the live entry"
    );
    assert_eq!(
        loader.runs(),
        1,
        "no POST for a different digest, even with fresh"
    );

    let same = call(&cache, &replacing("t1").with_fresh(true), &loader)
        .await
        .unwrap();
    assert!(token(&same) == "t2", "an equal digest issues");
    assert_eq!(loader.runs(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_failed_issuance_returns_its_error_and_keeps_the_entry() {
    for failing in [replacing("t1"), request().with_fresh(true)] {
        let cache = cache(HOUR);
        let loader = Loader::new(vec![
            Ok(issued("t1", HOUR)),
            Err(unavailable()),
            Ok(issued("t2", HOUR)),
        ]);
        call(&cache, &request(), &loader).await.unwrap();

        let failed = call(&cache, &failing, &loader).await;
        assert!(
            matches!(failed, Err(CanonicalError::ServiceUnavailable { .. })),
            "the issuance error is returned, never the old token"
        );

        let plain = call(&cache, &request(), &loader).await.unwrap();
        assert!(token(&plain) == "t1", "the entry stays after an error");
        assert_eq!(loader.runs(), 2, "the next plain call is a hit");

        // No hold: the next replacement attempt reaches the endpoint at once.
        let again = call(&cache, &replacing("t1"), &loader).await.unwrap();
        assert!(token(&again) == "t2", "a new attempt issues immediately");
        assert_eq!(loader.runs(), 3);
    }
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

    let conditional = request().replacing(&SecretString::from("older"));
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

    let conditional = request().replacing(&SecretString::from("t1"));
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
async fn a_rejection_of_a_replacement_removes_the_entry_it_replaced() {
    let cache = cache(HOUR);
    let loader = Loader::new(vec![
        Ok(issued("t1", HOUR)),
        Ok(Loaded::Rejected(RejectionReason::InvalidClient)),
        Ok(issued("t2", HOUR)),
    ]);
    call(&cache, &request(), &loader).await.unwrap();

    let rejected = call(&cache, &replacing("t1"), &loader).await.unwrap();
    assert!(matches!(rejected, ClientCredentialsOutcome::Rejected(_)));
    let next = call(&cache, &request(), &loader).await.unwrap();
    assert!(token(&next) == "t2", "the rejected key's entry is gone");
}

#[tokio::test(start_paused = true)]
async fn a_late_rejection_never_removes_a_newer_entry() {
    let cache = cache(HOUR);
    let key = cache.key_for(&request()).unwrap();
    let loader = Loader::new(vec![Ok(issued("t1", HOUR)), Ok(issued("t2", HOUR))]);
    call(&cache, &request(), &loader).await.unwrap();

    // An issuance that replaces t1 is rejected only after t1 was replaced
    // by t2: it must leave t2 alone.
    let replaced = {
        let state = cache.inner.lock();
        state.tokens.peek(&key).map(|entry| entry.seq)
    };
    call(&cache, &request().with_fresh(true), &loader)
        .await
        .unwrap();
    let flight = Flight {
        id: u64::MAX,
        outcome: watch::channel(None).1,
    };
    cache.inner.complete(
        &key,
        &flight,
        replaced,
        Ok(Loaded::Rejected(RejectionReason::InvalidClient)),
    );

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

#[test]
fn fingerprints_are_shared_by_clones_and_private_to_each_cache() {
    let first = cache(HOUR);
    let second = cache(HOUR);
    let req = ClientCredentialsRequest::new("svc", "123");
    let key = first.key_for(&req).unwrap();
    let shared = first.clone();
    let mac = first.inner.mac.as_ref().unwrap();
    mac.verify(b"123", &key.secret).unwrap();
    drop(first);
    assert!(key == shared.key_for(&req).unwrap());
    assert!(key != second.key_for(&req).unwrap());
}

#[tokio::test]
async fn missing_mac_prevents_issuance_even_with_zero_ttl() {
    for ttl in [HOUR, Duration::ZERO] {
        let mut cache = cache(ttl);
        Arc::get_mut(&mut cache.inner).unwrap().mac = None;
        let loader = Loader::new(vec![]);
        let outcome = call(&cache, &request(), &loader).await;
        assert!(matches!(outcome, Err(CanonicalError::Internal { .. })));
        assert_eq!(loader.runs(), 0);
    }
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
    S2sTokenCache::with_clock(ttl, max_entries, wall.clock())
}

/// A token valid for `valid_for` from the test wall's current time.
fn expiring(token: &str, valid_for: Duration, wall: &TestWall) -> Loaded {
    let identity = WireSecurityContext::new(Uuid::from_u128(1), Uuid::from_u128(2), vec![])
        .with_expires_at(wall.now() + valid_for);
    Loaded::Issued(Issued {
        result: ClientCredentialsResult::new(identity, CachePolicy::NoStore)
            .with_access_token(token),
        valid_until: Instant::now() + valid_for,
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
            .get(&request(), move || async move {
                late.advance(Duration::from_secs(60));
                Ok(token)
            })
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
    let cache = S2sTokenCache::new(HOUR, 1);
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
        state.tokens.len()
    };
    assert_eq!(stored, 1);
}

#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn a_panicking_issuance_is_internal_and_the_next_call_issues_again() {
    let cache = cache(HOUR);
    let panicked = cache
        .get(&request(), || async {
            panic!("loader failure");
        })
        .await;
    assert!(
        matches!(panicked, Err(CanonicalError::Internal { .. })),
        "{panicked:?}"
    );
    assert!(logs_contain("the S2S token issuance task ended early"));
    assert!(logs_contain("panicked"));
    assert!(!logs_contain("loader failure"), "never the panic payload");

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
    let conditional = replacing("t1");
    let outcome = cache
        .get(&conditional, move || async move {
            late.advance(Duration::from_secs(2));
            Ok(lapsing)
        })
        .await;

    assert!(
        matches!(outcome, Err(CanonicalError::ServiceUnavailable { .. })),
        "a failed replacement is an error, never the old token"
    );
    let unused = Loader::new(vec![]);
    let next = call(&cache, &request(), &unused).await.unwrap();
    assert!(token(&next) == "t1", "the live entry is still stored");
    assert_eq!(unused.runs(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_miss_for_other_credentials_never_displaces_a_stored_token() {
    let cache = S2sTokenCache::new(HOUR, 1);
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
#[tracing_test::traced_test]
async fn eviction_logs_carry_no_credential_or_fingerprint() {
    let cache = S2sTokenCache::new(HOUR, 1);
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
        let digest = cache.key_for(request).unwrap().secret;
        assert!(!logs_contain(&format!("{digest:?}")));
        let hex = digest.iter().fold(String::new(), |mut hex, byte| {
            use std::fmt::Write as _;
            write!(hex, "{byte:02x}").expect("writes to a String");
            hex
        });
        assert!(!logs_contain(&hex));
        assert!(!logs_contain(&hex.to_uppercase()));
    }
}

/// A waiter whose delivery expired must fail even if a newer token is available.
#[tokio::test(start_paused = true)]
async fn a_delayed_plain_waiter_never_falls_back_to_another_entry() {
    let wall = TestWall::new();
    let cache = cache_on(&wall, HOUR, 10);
    let key = cache.key_for(&request()).unwrap();

    // A cold miss: the plain waiter starts the issuance and is parked.
    let held = Loader::held(vec![Ok(expiring("t1", Duration::from_secs(100), &wall))]);
    let plain = request();
    let mut waiter = Box::pin(call(&cache, &plain, &held));
    assert!(
        tokio::time::timeout(Duration::ZERO, &mut waiter)
            .await
            .is_err(),
        "the waiter waits for the issuance"
    );
    let mut published = {
        let state = cache.inner.lock();
        state
            .flights
            .get(&key)
            .map(|flight| flight.outcome.clone())
            .expect("a running issuance")
    };
    held.release();
    let live = published
        .wait_for(Option::is_some)
        .await
        .map(|outcome| matches!(outcome.as_ref(), Some(FlightOutcome::Token(_))))
        .expect("the issuance publishes");
    assert!(live, "the issuance published a live token");

    // The delivered token expires; a newer live entry is stored meanwhile.
    wall.advance(Duration::from_secs(200));
    let newer = Loader::new(vec![Ok(expiring("t2", HOUR, &wall))]);
    let stored = call(&cache, &request(), &newer).await.unwrap();
    assert!(token(&stored) == "t2", "a newer entry is stored");

    let outcome = waiter.await;
    assert!(
        matches!(outcome, Err(CanonicalError::ServiceUnavailable { .. })),
        "the parked waiter gets its failed delivery, not another entry"
    );
}

/// R-6: monotonic validity starts at validation. A delayed insert can
/// already be expired even when the wall clock still precedes `exp`.
#[tokio::test(start_paused = true)]
async fn a_validity_that_ran_out_before_storing_is_never_restarted() {
    let wall = TestWall::new();
    let cache = cache_on(&wall, HOUR, 10);
    let issued_at_wall = wall.now();
    let outcome = cache
        .get(&request(), move || async move {
            let identity = WireSecurityContext::new(Uuid::from_u128(1), Uuid::from_u128(2), vec![])
                .with_expires_at(issued_at_wall + HOUR);
            let issued = Issued {
                result: ClientCredentialsResult::new(identity, CachePolicy::NoStore)
                    .with_access_token("late"),
                valid_until: Instant::now() + Duration::from_secs(2),
            };
            // Scheduling and the cache lock take longer than the validity.
            tokio::time::sleep(Duration::from_secs(3)).await;
            Ok(Loaded::Issued(issued))
        })
        .await;
    assert!(
        matches!(outcome, Err(CanonicalError::ServiceUnavailable { .. })),
        "an issuance that ran out before it was stored is a failed load"
    );
}

/// C-5: a lookup reads the clocks while it holds the cache lock, so a wait
/// for the lock is not time the token is assumed to still have.
#[tokio::test(start_paused = true)]
async fn a_lookup_reads_the_clocks_under_the_lock() {
    let held = Arc::new(std::sync::Mutex::new(Vec::<bool>::new()));
    let inner = Arc::new(std::sync::OnceLock::<std::sync::Weak<Inner>>::new());
    let wall: WallClock = {
        let (held, inner) = (Arc::clone(&held), Arc::clone(&inner));
        Arc::new(move || {
            let locked = inner
                .get()
                .and_then(std::sync::Weak::upgrade)
                .is_some_and(|inner| inner.state.try_lock().is_err());
            held.lock().expect("records").push(locked);
            time::UtcDateTime::from_unix_timestamp(1_000_000).expect("in range")
        })
    };
    let cache = S2sTokenCache::with_clock(HOUR, 10, wall);
    inner.set(Arc::downgrade(&cache.inner)).expect("set once");
    let loader = Loader::new(vec![Ok(issued("tok", HOUR))]);
    drop(call(&cache, &request(), &loader).await.expect("issued"));

    held.lock().expect("records").clear();
    assert_eq!(
        token(&call(&cache, &request(), &loader).await.expect("a hit")),
        "tok"
    );
    assert_eq!(
        *held.lock().expect("records"),
        vec![true],
        "a hit reads the wall clock once, with the lock held"
    );
}

/// Regression: with time frozen, recency once tied and eviction picked an
/// arbitrary entry. A hit (plain, or conditional on another digest) and a
/// stored token make the key most recently used; a forced miss does not
/// until its token is stored. The model below predicts every issuance.
#[tokio::test(start_paused = true)]
async fn lru_order_is_exact_while_time_is_frozen() {
    for capacity in [1, 3, 7] {
        let cache = S2sTokenCache::new(HOUR, capacity);
        let mut order = Vec::<u64>::new();
        let mut seed = 100_u64;
        for step in 0..300 {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let id = (seed >> 32) % 13;
            let name = format!("svc-{id}");
            let mut call_request = ClientCredentialsRequest::new(name.clone(), "secret");
            let conditional = step % 4 == 0;
            let forced = step % 9 == 0;
            if conditional {
                call_request = call_request.replacing(&SecretString::from("obsolete".to_owned()));
            }
            if forced {
                call_request = call_request.with_fresh(true);
            }
            // The digest takes precedence over `fresh`.
            let hit = order.contains(&id) && (conditional || !forced);
            let loader = Loader::new(vec![Ok(issued(&name, HOUR))]);
            let outcome = call(&cache, &call_request, &loader).await.unwrap();
            assert!(
                token(&outcome) == name,
                "the credential is the expected one"
            );
            assert_eq!(
                loader.runs(),
                usize::from(!hit),
                "step {step}, capacity {capacity}, key {id}, order {order:?}"
            );
            order.retain(|stored| *stored != id);
            order.push(id);
            if order.len() > capacity {
                order.remove(0);
            }
        }
    }
}

/// A forced or conditional call whose replacement fails is a miss: it does
/// not make the entry recently used, so the next new key evicts it.
#[tokio::test(start_paused = true)]
async fn a_failed_replacement_never_makes_the_entry_recently_used() {
    for failed in [request().with_fresh(true), replacing("a")] {
        let cache = S2sTokenCache::new(HOUR, 2);
        let (a, b) = (request(), ClientCredentialsRequest::new("other", "secret"));
        let c = ClientCredentialsRequest::new("third", "secret");
        let loader = Loader::new(vec![
            Ok(issued("a", HOUR)),
            Ok(issued("b", HOUR)),
            Err(unavailable()),
            Ok(issued("c", HOUR)),
            Ok(issued("a2", HOUR)),
        ]);
        call(&cache, &a, &loader).await.unwrap();
        call(&cache, &b, &loader).await.unwrap();
        assert!(call(&cache, &failed, &loader).await.is_err());
        call(&cache, &c, &loader).await.unwrap();

        assert!(
            token(&call(&cache, &b, &loader).await.unwrap()) == "b",
            "the credential is the expected one"
        );
        assert_eq!(loader.runs(), 4, "B is still stored");
        assert!(
            token(&call(&cache, &a, &loader).await.unwrap()) == "a2",
            "A was evicted"
        );
    }
}

/// Evicting a key's token while its issuance runs leaves the issuance and
/// its waiters alone: they all get its outcome, and a rejection removes
/// nothing else.
#[tokio::test(start_paused = true)]
async fn an_eviction_never_drops_a_running_issuance() {
    for rejected in [false, true] {
        let cache = S2sTokenCache::new(HOUR, 1);
        let other = ClientCredentialsRequest::new("other", "secret");
        call(
            &cache,
            &request(),
            &Loader::new(vec![Ok(issued("old", HOUR))]),
        )
        .await
        .unwrap();
        let held = Loader::held(vec![if rejected {
            Ok(Loaded::Rejected(RejectionReason::InvalidClient))
        } else {
            Ok(issued("new", HOUR))
        }]);
        let conditional = replacing("old");
        let mut leader = Box::pin(call(&cache, &conditional, &held));
        assert!(
            tokio::time::timeout(Duration::ZERO, &mut leader)
                .await
                .is_err()
        );

        // Another key's token evicts "old" while the issuance runs.
        call(
            &cache,
            &other,
            &Loader::new(vec![Ok(issued("other", HOUR))]),
        )
        .await
        .unwrap();
        let unused = Loader::new(vec![]);
        let (plain_request, forced_request) = (request(), request().with_fresh(true));
        let mut plain = Box::pin(call(&cache, &plain_request, &unused));
        let mut forced = Box::pin(call(&cache, &forced_request, &unused));
        assert!(
            tokio::time::timeout(Duration::ZERO, &mut plain)
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::ZERO, &mut forced)
                .await
                .is_err()
        );
        drop(leader);
        held.release();

        for outcome in [plain.await.unwrap(), forced.await.unwrap()] {
            if rejected {
                assert!(matches!(outcome, ClientCredentialsOutcome::Rejected(_)));
            } else {
                assert!(
                    token(&outcome) == "new",
                    "the credential is the expected one"
                );
            }
        }
        assert_eq!(held.runs(), 1);
        let stored = if rejected { &other } else { &plain_request };
        call(&cache, stored, &unused).await.unwrap();
        assert_eq!(unused.runs(), 0, "served from the entry");
        let flights = cache.inner.lock().flights.len();
        assert_eq!(flights, 0, "no issuance is left behind");
    }
}
