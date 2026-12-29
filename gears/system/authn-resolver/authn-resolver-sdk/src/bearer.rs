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
use crate::error::RejectionReason;
use crate::models::{AuthenticationOutcome, AuthenticationRequest};

/// The one text an unexpected failure carries across the trust boundary.
const OTHER_FAILURE: &str = "authentication failed";

/// A bearer failure with only the information safe to log. A rejected
/// workload credential is a resolver call failure, never a user rejection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum BearerFailure {
    /// The resolver rejected the presented bearer.
    #[error("bearer rejected")]
    Rejected(RejectionReason),
    /// The resolver was unavailable or timed out. Carries the category title.
    #[error("authentication unavailable")]
    Unavailable(&'static str),
    /// The resolver reported success but the context could not be built.
    #[error("unusable authentication result")]
    UnusableIdentity,
    /// Other resolver failures. Both fields are fixed diagnostic labels.
    #[error("authentication failed")]
    CallFailed {
        /// Canonical category title.
        category: &'static str,
        /// Stable reason for operators.
        reason: &'static str,
    },
}

impl From<BearerFailure> for AuthNError {
    fn from(failure: BearerFailure) -> Self {
        match failure {
            BearerFailure::Rejected(_) => Self::InvalidToken,
            BearerFailure::Unavailable(_) => Self::Unavailable,
            BearerFailure::UnusableIdentity | BearerFailure::CallFailed { .. } => {
                Self::Other(OTHER_FAILURE.to_owned())
            }
        }
    }
}

/// Validate a parsed bearer and build the context with the exchanged token
/// when present. Used by both the gateway and the bearer adapter.
///
/// # Errors
///
/// [`BearerFailure`] distinguishes a rejected bearer from a failed call
/// without exposing resolver diagnostics or credentials.
pub async fn authenticate_bearer(
    resolver: &dyn AuthNResolverApi,
    presented: &SecretString,
) -> Result<SecurityContext, BearerFailure> {
    let request = AuthenticationRequest::new(presented.clone());
    match resolver
        .authenticate(PlatformSecurityContext::outbound_marker(), request)
        .await
    {
        Ok(AuthenticationOutcome::Authenticated(result)) => result
            .security_context(presented)
            .map_err(|_| BearerFailure::UnusableIdentity),
        Ok(AuthenticationOutcome::Rejected(rejection)) => {
            Err(BearerFailure::Rejected(rejection.reason))
        }
        Err(err) => Err(map_error(&err)),
    }
}

fn map_error(err: &CanonicalError) -> BearerFailure {
    let category = err.title();
    match err {
        CanonicalError::ServiceUnavailable { .. } | CanonicalError::DeadlineExceeded { .. } => {
            BearerFailure::Unavailable(category)
        }
        CanonicalError::Unauthenticated { .. } => BearerFailure::CallFailed {
            category,
            reason: "workload_authentication_failed",
        },
        _ => BearerFailure::CallFailed {
            category,
            reason: "resolver_call_failed",
        },
    }
}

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
            authenticate_bearer(inner.as_ref(), &presented)
                .await
                .map_err(AuthNError::from)
        }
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
