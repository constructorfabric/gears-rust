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
/// Every call asks the resolver (reuse is decided below it, by the plugin and
/// the SDK cache) and maps the answer onto the coarse [`AuthNError`]:
/// `Rejected` → `InvalidToken`; `ServiceUnavailable` / `DeadlineExceeded` →
/// `Unavailable`; anything else — including a workload rejection (`401` of the
/// internal-token middleware) and an unusable success — → `Other` with a fixed
/// text. A workload rejection never becomes "invalid user token".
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

/// Publish an [`AuthNResolverBearerAuthenticator`] over the `AuthNResolverApi`
/// found in `hub` as the [`DynBearerAuthenticator`] of `hub`, unless one is
/// already registered there (an explicitly supplied authenticator wins).
///
/// Returns `true` when it registered one.
///
/// # Errors
///
/// When `hub` holds no `AuthNResolverApi` and no `DynBearerAuthenticator`.
pub fn publish_bearer_authenticator(hub: &ClientHub) -> anyhow::Result<bool> {
    publish_bearer_authenticator_from(hub, hub)
}

/// Like [`publish_bearer_authenticator`], but takes the `AuthNResolverApi` from
/// `source` (for example a gear's own Hub view, where a `consumes` proxy
/// lives) and publishes into `target` (the process-wide Hub the `OoP` runtime
/// reads after `start`).
///
/// # Errors
///
/// When `target` holds no `DynBearerAuthenticator` and `source` no
/// `AuthNResolverApi`.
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
