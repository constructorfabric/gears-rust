#![cfg(feature = "rest-client")]
#![allow(clippy::expect_used)]
//! A cache load runs as its own task inside the caller's span and on the
//! caller's subscriber (authn-resolver DESIGN §4.1), even when that subscriber is not the
//! global one and the load runs on another worker thread.
//!
//! One test in its own binary: a scoped subscriber in a binary whose other
//! tests run in parallel without one is subject to tracing's global caches.

use std::sync::{Arc, Mutex};

use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{
    AuthNClientOptions, AuthNResolverApi, AuthenticationOutcome, AuthenticationRequest,
    AuthenticationResult, CachePolicy, CachedAuthNResolver, WireSecurityContext,
};
use toolkit_security::PlatformSecurityContext;
use tracing::Instrument;
use uuid::Uuid;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_load_runs_in_the_callers_span_and_subscriber() {
    let buffer: &'static Mutex<Vec<u8>> = Box::leak(Box::default());
    let dispatch = tracing_test::internal::get_subscriber(
        tracing_test::internal::MockWriter::new(buffer),
        "trace",
    );
    // Scoped to this (non-worker) thread: the load's worker thread sees it
    // only if the cache carries it over.
    let _scoped = tracing::dispatcher::set_default(&dispatch);
    let mock = MockAuthNResolver::new();
    mock.on_authenticate(|_| {
        tracing::info!("resolver called");
        Ok(AuthenticationOutcome::Authenticated(
            AuthenticationResult::new(
                WireSecurityContext::new(Uuid::from_u128(1), Uuid::from_u128(2), Vec::new()),
                CachePolicy::NoStore,
            ),
        ))
    });
    let api: Arc<dyn AuthNResolverApi> = Arc::new(mock);
    let cache = CachedAuthNResolver::new(api, &AuthNClientOptions::default()).expect("options");

    let span = tracing::info_span!("caller_span");
    let outcome = cache
        .authenticate(
            PlatformSecurityContext::outbound_marker(),
            AuthenticationRequest::new("presented"),
        )
        .instrument(span)
        .await;

    assert!(outcome.is_ok(), "the call succeeds");
    let captured = String::from_utf8(buffer.lock().expect("buffer").clone()).expect("UTF-8");
    assert!(
        captured
            .lines()
            .any(|line| line.contains("caller_span") && line.contains("resolver called")),
        "the resolver's log line is in the caller's span, on the caller's subscriber"
    );
}
