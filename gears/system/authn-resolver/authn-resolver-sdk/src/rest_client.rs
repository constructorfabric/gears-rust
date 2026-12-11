//! Sanitised REST clients for [`AuthNResolverApi`] (authn-resolver DESIGN §3.2, §3.3).
//!
//! The generated clients turn every failure (a canonical Problem from the
//! resolver, a plaintext HTTP failure, a transport error) into a
//! `CanonicalError` whose text may come from the peer. Before a caller (or the
//! SDK cache) sees one, [`normalize`] rebuilds it with a fixed text per
//! category, keeping only the category and `retry_after`: a secret echoed by
//! a proxy or a misbehaving peer never reaches a log or a response. A success
//! whose identity has a nil subject or tenant is refused as `Internal` before
//! a caller (or the cache) sees it.

use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use time::UtcDateTime;
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_contract::runtime::resolving::EndpointResolver;
use toolkit_contract::wiring::ClientTuning;
use toolkit_security::PlatformSecurityContext;

use crate::cache::CachedAuthNResolver;
use crate::contract::AuthNResolverApi;
use crate::error::{Rejection, RejectionReason};
use crate::models::{
    AuthenticationOutcome, AuthenticationRequest, ClientCredentialsOutcome,
    ClientCredentialsRequest, WireSecret,
};
use crate::options::{AuthNClientOptions, AuthNClientOptionsError};
use crate::rest;

/// Error scope of a failed call to the `AuthN` resolver, as a consumer sees it.
#[resource_error(toolkit_gts::gts_id!("cf.core.authn_resolver.request.v1~"))]
struct AuthNResolverCall;

/// The fixed text of every normalised error.
const CALL_FAILED: &str = "the AuthN resolver call failed";

/// `err` rebuilt with a fixed text: only its category and `retry_after`
/// survive.
#[must_use]
pub fn normalize(err: &CanonicalError) -> CanonicalError {
    let retry_after = err.retry_after_seconds();
    match err {
        CanonicalError::Cancelled { .. } => AuthNResolverCall::cancelled().create(),
        CanonicalError::InvalidArgument { .. } => AuthNResolverCall::invalid_argument()
            .with_constraint("the AuthN resolver refused the request as invalid")
            .create(),
        CanonicalError::DeadlineExceeded { .. } => {
            AuthNResolverCall::deadline_exceeded("the AuthN resolver did not answer in time")
                .create()
        }
        CanonicalError::NotFound { .. } => AuthNResolverCall::not_found(CALL_FAILED)
            .with_resource("authn-resolver")
            .create(),
        CanonicalError::AlreadyExists { .. } => AuthNResolverCall::already_exists(CALL_FAILED)
            .with_resource("authn-resolver")
            .create(),
        CanonicalError::PermissionDenied { .. } => AuthNResolverCall::permission_denied()
            .with_reason("AUTHN_RESOLVER_CALL_DENIED")
            .create(),
        CanonicalError::ResourceExhausted { .. } => {
            let exhausted = AuthNResolverCall::resource_exhausted(CALL_FAILED)
                .with_quota_violation("authn-resolver", CALL_FAILED);
            match retry_after {
                Some(seconds) => exhausted
                    .with_quota_violation_retry_after_seconds(seconds)
                    .create(),
                None => exhausted.create(),
            }
        }
        CanonicalError::FailedPrecondition { .. } => AuthNResolverCall::failed_precondition()
            .with_precondition_violation("authn-resolver", CALL_FAILED, "STATE")
            .create(),
        CanonicalError::Aborted { .. } => AuthNResolverCall::aborted(CALL_FAILED)
            .with_resource("authn-resolver")
            .with_reason("AUTHN_RESOLVER_CALL_ABORTED")
            .create(),
        CanonicalError::OutOfRange { .. } => AuthNResolverCall::out_of_range(CALL_FAILED)
            .with_field_violation("body", CALL_FAILED, "OUT_OF_RANGE")
            .create(),
        CanonicalError::Unimplemented { .. } => {
            AuthNResolverCall::unimplemented("the AuthN plugin does not support this operation")
                .create()
        }
        CanonicalError::ServiceUnavailable { .. } => {
            let unavailable = CanonicalError::service_unavailable()
                .with_detail("the AuthN resolver is unavailable");
            match retry_after {
                Some(seconds) => unavailable.with_retry_after_seconds(seconds).create(),
                None => unavailable.create(),
            }
        }
        CanonicalError::DataLoss { .. } => AuthNResolverCall::data_loss(CALL_FAILED)
            .with_resource("authn-resolver")
            .create(),
        CanonicalError::Unauthenticated { .. } => CanonicalError::unauthenticated()
            .with_reason("AUTHN_RESOLVER_CALL_UNAUTHENTICATED")
            .create(),
        CanonicalError::Unknown { .. } => AuthNResolverCall::unknown(CALL_FAILED).create(),
        _ => CanonicalError::internal(CALL_FAILED).create(),
    }
}

/// The answer to a token that breaks the contract's bearer rule
/// ([`AuthenticationRequest::breaks_bearer_rule`]), given without an RPC:
/// the resolver would reject it, and a large one would not fit its body limit.
fn bearer_rule_rejection() -> AuthenticationOutcome {
    AuthenticationOutcome::Rejected(Rejection::new(RejectionReason::Invalid))
}

/// The error a success with an unusable identity becomes.
fn unusable_identity() -> CanonicalError {
    CanonicalError::internal("the AuthN resolver returned an unusable identity").create()
}

/// `outcome` unless it is a success whose identity has a nil subject or
/// tenant (how an anonymous context is represented): never a success.
///
/// # Errors
///
/// `Internal` for such a success.
pub fn usable_authentication(
    outcome: AuthenticationOutcome,
) -> Result<AuthenticationOutcome, CanonicalError> {
    match &outcome {
        AuthenticationOutcome::Authenticated(result) if !result.security_context.is_usable() => {
            Err(unusable_identity())
        }
        _ => Ok(outcome),
    }
}

/// As [`usable_authentication`], for an exchange.
///
/// # Errors
///
/// `Internal` for a success with an unusable identity.
/// An issued but empty access token is refused too: it is no credential,
/// and must never stand in for a rejected one.
pub fn usable_issuance(
    outcome: ClientCredentialsOutcome,
) -> Result<ClientCredentialsOutcome, CanonicalError> {
    match &outcome {
        ClientCredentialsOutcome::Issued(result) if !result.security_context.is_usable() => {
            Err(unusable_identity())
        }
        ClientCredentialsOutcome::Issued(result)
            if result
                .access_token
                .as_ref()
                .is_some_and(WireSecret::is_empty) =>
        {
            Err(CanonicalError::internal("the AuthN resolver issued an empty token").create())
        }
        _ => Ok(outcome),
    }
}

/// When a call started and how long it took, on the wall and the monotonic
/// clock, for the delivery check of the uncached client.
#[derive(Clone, Copy)]
struct CallTime {
    started: UtcDateTime,
    elapsed: std::time::Duration,
    now: UtcDateTime,
}

impl CallTime {
    /// Run `call`, then read the clocks.
    async fn of<T>(call: impl Future<Output = T>) -> (T, Self) {
        let (started, monotonic) = (UtcDateTime::now(), std::time::Instant::now());
        let output = call.await;
        let time = Self {
            started,
            elapsed: monotonic.elapsed(),
            now: UtcDateTime::now(),
        };
        (output, time)
    }

    /// Whether a credential expiring at `expires_at` has expired: by the wall
    /// clock now, or by the time it had left at the start of the call (so a
    /// wall clock set back during the call cannot revive it).
    fn expired(self, expires_at: Option<UtcDateTime>) -> bool {
        expires_at.is_some_and(|expires_at| {
            expires_at <= self.now
                || std::time::Duration::try_from(expires_at - self.started)
                    .map_or(true, |left| left <= self.elapsed)
        })
    }
}

/// The delivery check of the uncached client: an authentication whose
/// credential expired in transit is `Rejected(expired)`, as the SDK cache
/// answers it.
fn delivered_authentication(
    outcome: AuthenticationOutcome,
    time: CallTime,
) -> AuthenticationOutcome {
    match &outcome {
        AuthenticationOutcome::Authenticated(result)
            if time.expired(result.security_context.expires_at) =>
        {
            AuthenticationOutcome::Rejected(Rejection::new(RejectionReason::Expired))
        }
        _ => outcome,
    }
}

/// As [`delivered_authentication`], for an exchange: a token that expired in
/// transit is never delivered; the call failed (`ServiceUnavailable`), as the
/// SDK cache answers it.
fn delivered_issuance(
    outcome: ClientCredentialsOutcome,
    time: CallTime,
) -> Result<ClientCredentialsOutcome, CanonicalError> {
    match &outcome {
        ClientCredentialsOutcome::Issued(result)
            if time.expired(result.security_context.expires_at) =>
        {
            Err(CanonicalError::service_unavailable()
                .with_detail("the AuthN resolver issued an expired token")
                .create())
        }
        _ => Ok(outcome),
    }
}

/// [`AuthNResolverApi`] over REST at a fixed endpoint, with every error
/// normalised. Built by `#[toolkit::provides]` for a REST wiring.
pub struct AuthNResolverApiRestClient {
    inner: rest::AuthNResolverApiRestClient,
}

impl AuthNResolverApiRestClient {
    /// A client for the endpoint in `config`.
    ///
    /// # Errors
    ///
    /// Whatever building the `toolkit-http` client returns.
    pub fn new(config: ClientConfig) -> Result<Self, toolkit_http::HttpError> {
        Ok(Self {
            inner: rest::AuthNResolverApiRestClient::new(config)?,
        })
    }
}

#[async_trait]
impl AuthNResolverApi for AuthNResolverApiRestClient {
    async fn authenticate(
        &self,
        ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        if req.breaks_bearer_rule() {
            return Ok(bearer_rule_rejection());
        }
        let (outcome, time) = CallTime::of(self.inner.authenticate(ctx, req)).await;
        outcome
            .map_err(|e| normalize(&e))
            .and_then(usable_authentication)
            .map(|outcome| delivered_authentication(outcome, time))
    }

    async fn exchange_client_credentials(
        &self,
        ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        let (outcome, time) = CallTime::of(self.inner.exchange_client_credentials(ctx, req)).await;
        outcome
            .map_err(|e| normalize(&e))
            .and_then(usable_issuance)
            .and_then(|outcome| delivered_issuance(outcome, time))
    }
}

/// [`AuthNResolverApi`] over REST through the directory, with the SDK cache
/// (authn-resolver DESIGN §4.1) in front. Built by `#[toolkit::consumes]` with the default
/// options; each instance has its own cache.
///
/// Errors are normalised and a success with an unusable identity is refused
/// (`Internal`) before the cache sees it, so neither is ever stored.
pub struct AuthNResolverApiRestResolvingClient {
    inner: CachedAuthNResolver,
}

impl AuthNResolverApiRestResolvingClient {
    /// A client resolving `from_gear` through `resolver`, with
    /// [`AuthNClientOptions::default`], as `#[toolkit::consumes]` builds it.
    #[must_use]
    pub fn new(
        resolver: Arc<dyn EndpointResolver>,
        from_gear: impl Into<String>,
        tuning: ClientTuning,
    ) -> Self {
        Self {
            inner: CachedAuthNResolver::with_defaults(sanitized(resolver, from_gear, tuning)),
        }
    }

    /// As [`Self::new`], with `options`.
    ///
    /// # Errors
    ///
    /// When `options` do not pass [`AuthNClientOptions::validate`].
    pub fn with_options(
        resolver: Arc<dyn EndpointResolver>,
        from_gear: impl Into<String>,
        tuning: ClientTuning,
        options: &AuthNClientOptions,
    ) -> Result<Self, AuthNClientOptionsError> {
        Ok(Self {
            inner: CachedAuthNResolver::new(sanitized(resolver, from_gear, tuning), options)?,
        })
    }

    /// As [`Self::with_options`], with a cache on controlled `time` (tests
    /// only).
    ///
    /// # Errors
    ///
    /// When `options` do not pass [`AuthNClientOptions::validate`].
    #[cfg(feature = "test-util")]
    pub fn with_options_and_time(
        resolver: Arc<dyn EndpointResolver>,
        from_gear: impl Into<String>,
        tuning: ClientTuning,
        options: &AuthNClientOptions,
        time: &crate::cache::CacheTime,
    ) -> Result<Self, AuthNClientOptionsError> {
        Ok(Self {
            inner: CachedAuthNResolver::with_clock(
                sanitized(resolver, from_gear, tuning),
                options,
                crate::cache::Clock::controlled(time),
            )?,
        })
    }
}

/// The generated resolving client with every error normalised and unusable
/// identities refused.
fn sanitized(
    resolver: Arc<dyn EndpointResolver>,
    from_gear: impl Into<String>,
    tuning: ClientTuning,
) -> Arc<dyn AuthNResolverApi> {
    Arc::new(Sanitized {
        inner: rest::AuthNResolverApiRestResolvingClient::new(resolver, from_gear, tuning),
    })
}

struct Sanitized {
    inner: rest::AuthNResolverApiRestResolvingClient,
}

#[async_trait]
impl AuthNResolverApi for Sanitized {
    async fn authenticate(
        &self,
        ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        self.inner
            .authenticate(ctx, req)
            .await
            .map_err(|e| normalize(&e))
            .and_then(usable_authentication)
    }

    async fn exchange_client_credentials(
        &self,
        ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        self.inner
            .exchange_client_credentials(ctx, req)
            .await
            .map_err(|e| normalize(&e))
            .and_then(usable_issuance)
    }
}

#[async_trait]
impl AuthNResolverApi for AuthNResolverApiRestResolvingClient {
    async fn authenticate(
        &self,
        ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        // Before cache admission: a full cache must not answer an overload
        // error for a token the contract rejects anyway.
        if req.breaks_bearer_rule() {
            return Ok(bearer_rule_rejection());
        }
        self.inner.authenticate(ctx, req).await
    }

    async fn exchange_client_credentials(
        &self,
        ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        self.inner.exchange_client_credentials(ctx, req).await
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "rest_client_tests.rs"]
mod rest_client_tests;
