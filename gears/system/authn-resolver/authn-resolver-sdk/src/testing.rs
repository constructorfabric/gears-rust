//! Test double for consumers of the `AuthN` resolver (feature `test-util`).
//!
//! [`MockAuthNResolver`] implements [`AuthNResolverApi`] (and
//! [`AuthNResolverPluginBackend`], for resolver tests that need a backend).
//! Each operation is configured on its own, with a fixed answer or a closure
//! over the request; an operation that was not configured fails with an
//! explicit `Internal` error. Calls are counted and recorded per operation.
//! Instances are independent and safe to share across tasks.
//!
//! Diagnostics never carry a secret: `Debug` prints call counts only and the
//! assertion helpers name counts, never request contents. Tests read a secret
//! explicitly with [`WireSecret::expose_secret`](crate::WireSecret::expose_secret).
//!
//! ```ignore
//! use std::sync::Arc;
//! use authn_resolver_sdk::AuthNResolverApi;
//! use authn_resolver_sdk::testing::MockAuthNResolver;
//!
//! let mock = Arc::new(MockAuthNResolver::new());
//! mock.on_authenticate(|req| {
//!     Ok(if req.bearer_token.expose_secret() == "good" {
//!         MockAuthNResolver::authenticated(identity())
//!     } else {
//!         MockAuthNResolver::rejected(RejectionReason::Invalid)
//!     })
//! });
//! mock.exchange_returns(Ok(MockAuthNResolver::issued(identity(), "s2s-token")));
//! hub.register::<dyn AuthNResolverApi>(mock.clone());
//! // … exercise the consumer …
//! assert_eq!(mock.authenticate_call_count(), 1);
//! ```

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use crate::contract::{AuthNResolverApi, AuthNResolverPluginBackend};
use crate::error::{Rejection, RejectionReason};
use crate::models::{
    AuthenticationOutcome, AuthenticationRequest, AuthenticationResult, CachePolicy,
    ClientCredentialsOutcome, ClientCredentialsRequest, ClientCredentialsResult, WireSecret,
    WireSecurityContext,
};

type Responder<Req, Out> = Arc<dyn Fn(&Req) -> Result<Out, CanonicalError> + Send + Sync>;

/// One operation: its responder and the requests it saw.
struct Operation<Req, Out> {
    name: &'static str,
    responder: Mutex<Option<Responder<Req, Out>>>,
    calls: Mutex<Vec<Req>>,
}

impl<Req: Clone, Out> Operation<Req, Out> {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            responder: Mutex::new(None),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn set(&self, responder: Responder<Req, Out>) {
        *self
            .responder
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(responder);
    }

    fn call(&self, req: Req) -> Result<Out, CanonicalError> {
        let responder = self
            .responder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let answer = match &responder {
            Some(responder) => responder(&req),
            None => Err(CanonicalError::internal(format!(
                "MockAuthNResolver: {} is not configured",
                self.name
            ))
            .create()),
        };
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(req);
        answer
    }

    fn calls(&self) -> Vec<Req> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn count(&self) -> usize {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    fn assert_not_called(&self) {
        let count = self.count();
        assert!(
            count == 0,
            "MockAuthNResolver: expected no {} calls, got {count}",
            self.name
        );
    }
}

/// Configurable [`AuthNResolverApi`] for tests. See the [module docs](self).
pub struct MockAuthNResolver {
    authenticate: Operation<AuthenticationRequest, AuthenticationOutcome>,
    exchange: Operation<ClientCredentialsRequest, ClientCredentialsOutcome>,
}

impl Default for MockAuthNResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl MockAuthNResolver {
    /// A mock with neither operation configured.
    #[must_use]
    pub fn new() -> Self {
        Self {
            authenticate: Operation::new("authenticate"),
            exchange: Operation::new("exchange_client_credentials"),
        }
    }

    /// Answer `authenticate` with `responder(request)`.
    pub fn on_authenticate<F>(&self, responder: F) -> &Self
    where
        F: Fn(&AuthenticationRequest) -> Result<AuthenticationOutcome, CanonicalError>
            + Send
            + Sync
            + 'static,
    {
        self.authenticate.set(Arc::new(responder));
        self
    }

    /// Answer every `authenticate` with `answer`.
    pub fn authenticate_returns(
        &self,
        answer: Result<AuthenticationOutcome, CanonicalError>,
    ) -> &Self {
        self.on_authenticate(move |_| answer.clone())
    }

    /// Answer `exchange_client_credentials` with `responder(request)`.
    pub fn on_exchange<F>(&self, responder: F) -> &Self
    where
        F: Fn(&ClientCredentialsRequest) -> Result<ClientCredentialsOutcome, CanonicalError>
            + Send
            + Sync
            + 'static,
    {
        self.exchange.set(Arc::new(responder));
        self
    }

    /// Answer every `exchange_client_credentials` with `answer`.
    pub fn exchange_returns(
        &self,
        answer: Result<ClientCredentialsOutcome, CanonicalError>,
    ) -> &Self {
        self.on_exchange(move |_| answer.clone())
    }

    /// The `authenticate` requests seen so far, in order.
    #[must_use]
    pub fn authenticate_calls(&self) -> Vec<AuthenticationRequest> {
        self.authenticate.calls()
    }

    /// How many times `authenticate` was called.
    #[must_use]
    pub fn authenticate_call_count(&self) -> usize {
        self.authenticate.count()
    }

    /// The `exchange_client_credentials` requests seen so far, in order.
    #[must_use]
    pub fn exchange_calls(&self) -> Vec<ClientCredentialsRequest> {
        self.exchange.calls()
    }

    /// How many times `exchange_client_credentials` was called.
    #[must_use]
    pub fn exchange_call_count(&self) -> usize {
        self.exchange.count()
    }

    /// Panic unless `authenticate` was never called. The message names the
    /// count only.
    ///
    /// # Panics
    ///
    /// When `authenticate` was called.
    pub fn assert_authenticate_not_called(&self) {
        self.authenticate.assert_not_called();
    }

    /// Panic unless `exchange_client_credentials` was never called. The
    /// message names the count only.
    ///
    /// # Panics
    ///
    /// When `exchange_client_credentials` was called.
    pub fn assert_exchange_not_called(&self) {
        self.exchange.assert_not_called();
    }

    /// `Authenticated` with `identity`, not reusable.
    #[must_use]
    pub fn authenticated(identity: WireSecurityContext) -> AuthenticationOutcome {
        AuthenticationOutcome::Authenticated(AuthenticationResult::new(
            identity,
            CachePolicy::NoStore,
        ))
    }

    /// `Issued` with `identity` and `access_token`, not reusable.
    #[must_use]
    pub fn issued(
        identity: WireSecurityContext,
        access_token: impl Into<WireSecret>,
    ) -> ClientCredentialsOutcome {
        ClientCredentialsOutcome::Issued(
            ClientCredentialsResult::new(identity, CachePolicy::NoStore)
                .with_access_token(access_token),
        )
    }

    /// `Rejected` with `reason`, for `authenticate`.
    #[must_use]
    pub fn rejected(reason: RejectionReason) -> AuthenticationOutcome {
        AuthenticationOutcome::Rejected(Rejection::new(reason))
    }

    /// `Rejected` with `reason`, for `exchange_client_credentials`.
    #[must_use]
    pub fn credentials_rejected(reason: RejectionReason) -> ClientCredentialsOutcome {
        ClientCredentialsOutcome::Rejected(Rejection::new(reason))
    }
}

impl fmt::Debug for MockAuthNResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MockAuthNResolver")
            .field("authenticate_calls", &self.authenticate.count())
            .field("exchange_calls", &self.exchange.count())
            .finish()
    }
}

#[async_trait]
impl AuthNResolverApi for MockAuthNResolver {
    async fn authenticate(
        &self,
        _ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        self.authenticate.call(req)
    }

    async fn exchange_client_credentials(
        &self,
        _ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        self.exchange.call(req)
    }
}

#[async_trait]
impl AuthNResolverPluginBackend for MockAuthNResolver {
    async fn authenticate(
        &self,
        _ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        self.authenticate.call(req)
    }

    async fn exchange_client_credentials(
        &self,
        _ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        self.exchange.call(req)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "testing_tests.rs"]
mod testing_tests;
