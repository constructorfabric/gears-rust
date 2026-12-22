#![allow(clippy::expect_used)]
//! A load must inherit the caller's span and scoped subscriber across worker
//! threads (authn-resolver DESIGN §4.1). Install the subscriber before this
//! test's callsites first compute interest, even when tests run in parallel.

use std::sync::{Arc, Mutex};

use super::CachedAuthNResolver;
use crate::contract::AuthNResolverApi;
use crate::models::{
    AuthenticationOutcome, AuthenticationRequest, AuthenticationResult, CachePolicy,
    WireSecurityContext,
};
use crate::options::AuthNClientOptions;
use crate::testing::MockAuthNResolver;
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
