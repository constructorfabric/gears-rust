//! Sanitised REST clients for [`AuthNResolverApi`] (authn-resolver DESIGN §3.2, §3.3).
//!
//! Peers may echo secrets in errors. Before delivery or caching, [`normalize`]
//! replaces error text and preserves only the category and `retry_after`.
//! A nil subject or tenant turns a success into `Internal`.

mod transport;

use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use time::UtcDateTime;
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_contract::runtime::resolving::{DirectoryResolvingClient, EndpointResolver};
use toolkit_contract::runtime::transport_error::TransportError;
use toolkit_contract::wiring::ClientTuning;
use toolkit_security::PlatformSecurityContext;
use transport::Transport;

use crate::cache::{CachedAuthNResolver, Now, expired_token};
use crate::contract::AuthNResolverApi;
use crate::error::{Rejection, RejectionReason};
use crate::models::{
    AuthenticationOutcome, AuthenticationRequest, ClientCredentialsOutcome,
    ClientCredentialsRequest,
};
use crate::options::{AuthNClientOptions, AuthNClientOptionsError};

/// Error scope of a failed call to the `AuthN` resolver, as a consumer sees it.
#[resource_error(toolkit_gts::gts_id!("cf.core.authn_resolver.request.v1~"))]
struct AuthNResolverCall;

/// The fixed text of every normalised error.
const CALL_FAILED: &str = "the AuthN resolver call failed";

fn deadline_exceeded() -> CanonicalError {
    AuthNResolverCall::deadline_exceeded("the AuthN resolver did not answer in time").create()
}

/// `err` rebuilt with a fixed text: only its category and `retry_after`
/// survive.
#[must_use]
fn normalize(err: &CanonicalError) -> CanonicalError {
    let retry_after = err.retry_after_seconds();
    match err {
        CanonicalError::Cancelled { .. } => AuthNResolverCall::cancelled().create(),
        CanonicalError::InvalidArgument { .. } => AuthNResolverCall::invalid_argument()
            .with_constraint("the AuthN resolver refused the request as invalid")
            .create(),
        CanonicalError::DeadlineExceeded { .. } => deadline_exceeded(),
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

/// Reject [`AuthenticationRequest::breaks_bearer_rule`] violations locally
/// so even oversized tokens get the resolver's rejection without an RPC.
fn bearer_rule_rejection() -> AuthenticationOutcome {
    AuthenticationOutcome::Rejected(Rejection::new(RejectionReason::Invalid))
}

/// The error a success with an unusable identity becomes.
fn unusable_identity() -> CanonicalError {
    CanonicalError::internal("the AuthN resolver returned an unusable identity").create()
}

/// Prevent a successful response from creating an anonymous context.
///
/// # Errors
///
/// `Internal` if the authenticated subject or tenant is nil or the exchanged token is empty.
pub fn usable_authentication(
    outcome: AuthenticationOutcome,
) -> Result<AuthenticationOutcome, CanonicalError> {
    if let AuthenticationOutcome::Authenticated(result) = &outcome {
        if !result.security_context.is_usable() {
            return Err(unusable_identity());
        }
        result.checked_access_token()?;
    }
    Ok(outcome)
}

/// Apply [`usable_authentication`] checks to an exchange.
///
/// # Errors
///
/// `Internal` for an unusable identity or an empty issued token.
pub fn usable_issuance(
    outcome: ClientCredentialsOutcome,
) -> Result<ClientCredentialsOutcome, CanonicalError> {
    match &outcome {
        ClientCredentialsOutcome::Issued(result) if !result.security_context.is_usable() => {
            Err(unusable_identity())
        }
        ClientCredentialsOutcome::Issued(result) if result.access_token.is_empty() => {
            Err(CanonicalError::internal("the AuthN resolver issued an empty token").create())
        }
        // An older or third-party resolver may send an inbound policy on
        // an exchange refusal. Never propagate it through S2S backoff.
        ClientCredentialsOutcome::Rejected(rejection) => Ok(ClientCredentialsOutcome::Rejected(
            Rejection::new(rejection.reason),
        )),
        _ => Ok(outcome),
    }
}

/// When a call started and how long it took, on the wall and the monotonic
/// clock, for the delivery check of the uncached client.
#[derive(Clone, Copy)]
struct CallTime {
    started: Now,
    now: Now,
}

impl CallTime {
    /// Run `call`, then read the clocks.
    async fn of<T>(call: impl Future<Output = T>) -> (T, Self) {
        let started = Now::system();
        let output = call.await;
        (
            output,
            Self {
                started,
                now: Now::system(),
            },
        )
    }

    /// Check both wall time and the lifetime remaining at RPC start
    /// so a clock rollback cannot revive a credential.
    fn expired(self, expires_at: Option<UtcDateTime>) -> bool {
        self.now.expired_since(self.started, expires_at)
    }
}

/// Match the cache by returning `Rejected(expired)` for expiry in transit.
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

/// As in the cache, an issued token expiring in transit yields `ServiceUnavailable`.
fn delivered_issuance(
    outcome: ClientCredentialsOutcome,
    time: CallTime,
) -> Result<ClientCredentialsOutcome, CanonicalError> {
    match &outcome {
        ClientCredentialsOutcome::Issued(result)
            if time.expired(result.security_context.expires_at) =>
        {
            Err(expired_token())
        }
        _ => Ok(outcome),
    }
}

/// [`AuthNResolverApi`] over REST at a fixed endpoint, with every error
/// normalised. Built by `#[toolkit::provides]` for a REST wiring.
pub struct AuthNResolverApiRestClient {
    inner: Transport,
}

impl AuthNResolverApiRestClient {
    /// A client for the endpoint in `config`. Requires HTTPS unless the caller
    /// explicitly sets `ClientConfig::with_require_tls(false)`.
    ///
    /// # Errors
    ///
    /// A plaintext endpoint without that opt-out returns `HttpError::InvalidScheme`.
    /// Other errors come from building the `toolkit-http` client.
    pub fn new(config: ClientConfig) -> Result<Self, toolkit_http::HttpError> {
        Ok(Self {
            inner: Transport::new(config)?,
        })
    }
}

#[async_trait]
impl AuthNResolverApi for AuthNResolverApiRestClient {
    async fn authenticate(
        &self,
        _ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        if req.breaks_bearer_rule() {
            return Ok(bearer_rule_rejection());
        }
        let (outcome, time) = CallTime::of(self.inner.authenticate(&req)).await;
        outcome
            .and_then(usable_authentication)
            .map(|outcome| delivered_authentication(outcome, time))
    }

    async fn exchange_client_credentials(
        &self,
        _ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        let (outcome, time) = CallTime::of(self.inner.exchange_client_credentials(&req)).await;
        outcome
            .and_then(usable_issuance)
            .and_then(|outcome| delivered_issuance(outcome, time))
    }
}

/// Directory-resolved [`AuthNResolverApi`] with a per-client SDK cache
/// (authn-resolver DESIGN §4.1). `#[toolkit::consumes]` uses default options.
/// Requires HTTPS unless `ClientTuning::require_tls` is explicitly `Some(false)`.
/// Errors are normalised and unusable identities rejected before caching.
pub struct AuthNResolverApiRestResolvingClient {
    inner: CachedAuthNResolver,
}

impl AuthNResolverApiRestResolvingClient {
    /// `Transport::new` requires TLS whatever the build and the TLS mode, so
    /// `#[toolkit::consumes]` refuses a plaintext static endpoint at start-up
    /// (`toolkit::discovery::ClientTlsDefault`).
    pub const REQUIRES_TLS_BY_DEFAULT: bool = true;

    /// A client resolving `from_gear` through `resolver`, with
    /// [`AuthNClientOptions::default`], as `#[toolkit::consumes]` builds it.
    /// For an HTTP timeout above 30s the inbound load budget grows to the
    /// timeout plus 5s for discovery, up to 24h.
    #[must_use]
    pub fn new(
        resolver: Arc<dyn EndpointResolver>,
        from_gear: impl Into<String>,
        tuning: ClientTuning,
    ) -> Self {
        let timeout = tuning.timeout;
        Self {
            inner: CachedAuthNResolver::with_defaults(
                sanitized(resolver, from_gear, tuning),
                timeout,
            ),
        }
    }

    /// As [`Self::new`], using the exact acquisition timeouts in `options`.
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

/// The resolving client with every error normalised and unusable
/// identities refused.
fn sanitized(
    resolver: Arc<dyn EndpointResolver>,
    from_gear: impl Into<String>,
    tuning: ClientTuning,
) -> Arc<dyn AuthNResolverApi> {
    Arc::new(Sanitized {
        inner: DirectoryResolvingClient::new(resolver, from_gear, tuning, |config| {
            Transport::new(config).map_err(TransportError::network)
        }),
    })
}

struct Sanitized {
    inner: DirectoryResolvingClient<Transport>,
}

#[async_trait]
impl AuthNResolverApi for Sanitized {
    async fn authenticate(
        &self,
        _ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        self.inner
            .resolved()
            .await
            .map_err(transport::map_error)?
            .authenticate(&req)
            .await
            .and_then(usable_authentication)
    }

    async fn exchange_client_credentials(
        &self,
        _ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        self.inner
            .resolved()
            .await
            .map_err(transport::map_error)?
            .exchange_client_credentials(&req)
            .await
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
