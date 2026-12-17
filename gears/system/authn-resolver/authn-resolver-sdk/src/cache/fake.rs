//! Test support for the cache: a gated resolver and a clock on paused Tokio time.
#![allow(clippy::expect_used)]

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use time::UtcDateTime;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

use super::{CachedAuthNResolver, Clock};
use crate::contract::AuthNResolverApi;
use crate::models::{
    AuthenticationOutcome, AuthenticationRequest, ClientCredentialsOutcome,
    ClientCredentialsRequest, WireSecurityContext,
};
use crate::options::AuthNClientOptions;
use crate::testing::MockAuthNResolver;

/// A resolver that records and answers through `mock`, then (when gated)
/// holds each answer until [`Self::release`].
pub(super) struct Fake {
    pub(super) mock: MockAuthNResolver,
    gated: AtomicBool,
    /// Whether `fresh` calls are held too.
    gate_fresh: AtomicBool,
    gate: Semaphore,
}

impl Fake {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            mock: MockAuthNResolver::new(),
            gated: AtomicBool::new(false),
            gate_fresh: AtomicBool::new(false),
            gate: Semaphore::new(0),
        })
    }

    /// Hold every answer from now on until released.
    pub(super) fn hold(&self) {
        self.gated.store(true, Ordering::SeqCst);
        self.gate_fresh.store(true, Ordering::SeqCst);
    }

    /// Hold only plain (`fresh = false`) answers from now on.
    pub(super) fn hold_plain(&self) {
        self.gated.store(true, Ordering::SeqCst);
        self.gate_fresh.store(false, Ordering::SeqCst);
    }

    /// Let `n` held answers through.
    pub(super) fn release(&self, n: usize) {
        self.gate.add_permits(n);
    }

    async fn pass(&self, fresh: bool) {
        if self.gated.load(Ordering::SeqCst) && (!fresh || self.gate_fresh.load(Ordering::SeqCst)) {
            self.gate.acquire().await.expect("gate").forget();
        }
    }
}

#[async_trait]
impl AuthNResolverApi for Fake {
    async fn authenticate(
        &self,
        ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        let fresh = req.fresh;
        let answer = self.mock.authenticate(ctx, req).await;
        self.pass(fresh).await;
        answer
    }

    async fn exchange_client_credentials(
        &self,
        ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        let fresh = req.fresh;
        let answer = self.mock.exchange_client_credentials(ctx, req).await;
        self.pass(fresh).await;
        answer
    }
}

/// The wall clock of a test: a fixed base plus the paused Tokio time elapsed.
#[derive(Clone, Copy)]
pub(super) struct TestTime {
    start: Instant,
    /// Wall-clock shift in milliseconds (negative: rewound). Leaked per test.
    shift: &'static AtomicI64,
}

thread_local! {
    /// The test time of the test running on this thread (a current-thread
    /// runtime), for results that carry an expiry.
    static CURRENT: Cell<Option<TestTime>> = const { Cell::new(None) };
}

impl TestTime {
    pub(super) fn start() -> Self {
        let time = Self {
            start: Instant::now(),
            shift: Box::leak(Box::new(AtomicI64::new(0))),
        };
        CURRENT.set(Some(time));
        time
    }

    /// The test time of this thread's latest [`Self::start`], if any.
    pub(super) fn current() -> Option<Self> {
        CURRENT.get()
    }

    pub(super) fn wall(self) -> UtcDateTime {
        UtcDateTime::from_unix_timestamp(1_767_225_600).expect("base")
            + (Instant::now() - self.start)
            + time::Duration::milliseconds(self.shift.load(Ordering::SeqCst))
    }

    /// Move the wall clock (only) back by `by`.
    pub(super) fn rewind(self, by: Duration) {
        let millis = i64::try_from(by.as_millis()).expect("millis");
        self.shift.fetch_sub(millis, Ordering::SeqCst);
    }

    /// Move the wall clock (only) forward by `by`.
    pub(super) fn jump(self, by: Duration) {
        let millis = i64::try_from(by.as_millis()).expect("millis");
        self.shift.fetch_add(millis, Ordering::SeqCst);
    }

    /// The wall clock `offset` from now.
    pub(super) fn wall_in(self, offset: Duration) -> UtcDateTime {
        self.wall() + offset
    }

    /// The wall clock `offset` ago.
    pub(super) fn wall_ago(self, offset: Duration) -> UtcDateTime {
        self.wall() - offset
    }

    /// The cache's clock: this wall clock, and jitter at the middle.
    pub(super) fn clock(self) -> Clock {
        self.clock_with_jitter(0.5)
    }

    /// The cache's clock with a fixed `jitter`.
    pub(super) fn clock_with_jitter(self, jitter: f64) -> Clock {
        Clock::new(move || self.wall(), move || jitter)
    }
}

/// A cache over `fake` with `options` and the test clock.
pub(super) fn cached(
    fake: &Arc<Fake>,
    options: &AuthNClientOptions,
    time: TestTime,
) -> CachedAuthNResolver {
    let api: Arc<dyn AuthNResolverApi> = Arc::<Fake>::clone(fake);
    CachedAuthNResolver::with_clock(api, options, time.clock()).expect("valid options")
}

/// As [`cached`], with a fixed `jitter`.
pub(super) fn cached_with_jitter(
    fake: &Arc<Fake>,
    options: &AuthNClientOptions,
    time: TestTime,
    jitter: f64,
) -> CachedAuthNResolver {
    let api: Arc<dyn AuthNResolverApi> = Arc::<Fake>::clone(fake);
    CachedAuthNResolver::with_clock(api, options, time.clock_with_jitter(jitter))
        .expect("valid options")
}

/// A usable identity for subject `n`.
pub(super) fn identity(n: u128) -> WireSecurityContext {
    WireSecurityContext::new(Uuid::from_u128(n), Uuid::from_u128(1000), Vec::new())
}

/// Poison `mutex` the way a panic inside the cache would: a thread panics
/// while it holds the lock.
pub(super) fn poison<T: Send>(mutex: &std::sync::Mutex<T>) {
    std::thread::scope(|scope| {
        let poisoner = scope.spawn(|| {
            let _guard = mutex.lock();
            panic!("poisoning the cache state");
        });
        assert!(poisoner.join().is_err(), "the poisoner panicked");
    });
    assert!(mutex.is_poisoned());
}

/// `call`, failing the test instead of hanging when it never finishes (the
/// paused clock jumps to the limit once every task waits).
pub(super) async fn within<F: std::future::Future>(call: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(3600), call)
        .await
        .expect("the call finished")
}

/// Start `call` up to its first wait, without running it further: a waiter
/// that wakes only after its delivery was published.
pub(super) fn parked<F: std::future::Future>(call: F) -> std::pin::Pin<Box<F>> {
    use std::task::{Context, Waker};
    let mut call = Box::pin(call);
    let poll = call.as_mut().poll(&mut Context::from_waker(Waker::noop()));
    assert!(poll.is_pending(), "the call waits for its load");
    call
}

/// Let spawned loads and waiters run.
pub(super) async fn settle() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

pub(super) fn ctx() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}
