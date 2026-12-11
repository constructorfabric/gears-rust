//! Adapter from [`AuthNResolverApi`] to the transport-agnostic
//! [`BearerAuthenticator`] trait.
//!
//! The HTTP/gRPC middleware in `toolkit-http-middleware` depends only on
//! [`BearerAuthenticator`] (owned by `toolkit-security`) so it need not know
//! about the `AuthN` resolver at all. This adapter is the concrete bridge,
//! supplied at the gear/bootstrap layer (`cpt-cf-adr-two-plane-auth`).
//!
//! # Example
//!
//! ```ignore
//! use std::sync::Arc;
//! use authn_resolver_sdk::{AuthNResolverApi, AuthNResolverBearerAuthenticator};
//!
//! let api: Arc<dyn AuthNResolverApi> = hub.get::<dyn AuthNResolverApi>()?;
//! let authenticator = AuthNResolverBearerAuthenticator::new(api);
//! // or publish it for the OoP runtime: bearer::publish_bearer_authenticator(&hub)
//! ```

use std::future::Future;
use std::sync::Arc;

use secrecy::SecretString;
use toolkit::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{
    AuthNError, BearerAuthenticator, DynBearerAuthenticator, PlatformSecurityContext,
    SecurityContext,
};

use crate::contract::AuthNResolverApi;
use crate::models::{AuthenticationOutcome, AuthenticationRequest};

/// The one text an unexpected failure carries across the trust boundary.
const OTHER_FAILURE: &str = "authentication failed";

/// Wraps an [`AuthNResolverApi`] so it satisfies [`BearerAuthenticator`].
///
/// The SDK and plugin handle reuse. Only `Rejected` maps to
/// [`AuthNError::InvalidToken`]. Unavailability and deadlines map to
/// `Unavailable`. Other failures, including workload `401` and unusable
/// successes, map to `Other` with fixed text.
#[derive(Clone)]
pub struct AuthNResolverBearerAuthenticator {
    inner: Arc<dyn AuthNResolverApi>,
}

impl AuthNResolverBearerAuthenticator {
    /// An adapter over `inner`.
    #[must_use]
    pub fn new(inner: Arc<dyn AuthNResolverApi>) -> Self {
        Self { inner }
    }
}

impl std::fmt::Debug for AuthNResolverBearerAuthenticator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthNResolverBearerAuthenticator")
            .finish_non_exhaustive()
    }
}

impl BearerAuthenticator for AuthNResolverBearerAuthenticator {
    fn authenticate(
        &self,
        token: &str,
    ) -> impl Future<Output = Result<SecurityContext, AuthNError>> + Send {
        // Owned state so the returned future is `'static + Send`.
        let inner = Arc::clone(&self.inner);
        let presented = SecretString::from(token.to_owned());
        async move {
            let request = AuthenticationRequest::new(presented.clone());
            match inner
                .authenticate(PlatformSecurityContext::outbound_marker(), request)
                .await
            {
                Ok(AuthenticationOutcome::Authenticated(result)) => result
                    .security_context(&presented)
                    .map_err(|_| AuthNError::Other(OTHER_FAILURE.to_owned())),
                Ok(AuthenticationOutcome::Rejected(_)) => Err(AuthNError::InvalidToken),
                Err(err) => Err(map_error(&err)),
            }
        }
    }
}

/// Map a call failure onto [`AuthNError`]. Never carries the error's text.
fn map_error(err: &CanonicalError) -> AuthNError {
    match err {
        CanonicalError::ServiceUnavailable { .. } | CanonicalError::DeadlineExceeded { .. } => {
            AuthNError::Unavailable
        }
        _ => AuthNError::Other(OTHER_FAILURE.to_owned()),
    }
}

/// Register [`AuthNResolverBearerAuthenticator`] over the hub's `AuthNResolverApi`.
/// Returns `false` if a [`DynBearerAuthenticator`] already exists, `true` on registration.
///
/// # Errors
///
/// When `hub` holds neither an authenticator nor a resolver.
pub fn publish_bearer_authenticator(hub: &ClientHub) -> anyhow::Result<bool> {
    publish_bearer_authenticator_from(hub, hub)
}

/// Like [`publish_bearer_authenticator`], using the `consumes` proxy in
/// `source` (gear hub) and publishing to `target` (the process hub the
/// `OoP` runtime reads after `start`).
///
/// # Errors
///
/// When `target` lacks a `DynBearerAuthenticator` and `source` lacks an `AuthNResolverApi`.
pub fn publish_bearer_authenticator_from(
    source: &ClientHub,
    target: &ClientHub,
) -> anyhow::Result<bool> {
    if target.try_get::<DynBearerAuthenticator>().is_some() {
        return Ok(false);
    }
    let api = source.get::<dyn AuthNResolverApi>().map_err(|e| {
        anyhow::anyhow!("no AuthNResolverApi to publish a bearer authenticator: {e}")
    })?;
    let bridge = DynBearerAuthenticator::new(AuthNResolverBearerAuthenticator::new(api));
    target.register::<DynBearerAuthenticator>(Arc::new(bridge));
    Ok(true)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "bearer_tests.rs"]
mod bearer_tests;
