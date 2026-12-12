//! Error types for the Oidc `AuthN` plugin.
//!
//! Internal errors are typed as [`AuthNError`] for rich diagnostics and metrics.
//! At the plugin boundary each is either a rejection (an answer about the
//! credential) or a `CanonicalError` with a fixed message, by operation:
//! [`AuthNError::inbound`] for `authenticate`, [`AuthNError::exchange`] for the
//! client-credentials exchange.

use authn_resolver_sdk::RejectionReason;
use thiserror::Error;
use toolkit_canonical_errors::CanonicalError;
use toolkit_macros::domain_model;
use tracing::debug;

/// Internal, richly-typed error enum for the Oidc `AuthN` plugin.
///
/// Validation errors of a presented token become a rejection; connectivity
/// errors become `ServiceUnavailable`; anything about an issued token or the
/// token endpoint's answer becomes `Internal`.
#[domain_model]
#[derive(Debug, PartialEq, Eq, Error)]
pub enum AuthNError {
    /// JWT signature verification failed.
    #[error("signature invalid")]
    SignatureInvalid,

    /// The local crypto backend cannot verify tokens.
    #[error("crypto backend unavailable: {0}")]
    CryptoUnavailable(String),

    /// Bearer token is not a JWT and opaque token introspection is unsupported.
    #[error("unsupported token format")]
    UnsupportedTokenFormat,

    /// JWT `exp` claim is in the past.
    #[error("token expired")]
    TokenExpired,

    /// JWT `iss` claim is not in the trusted issuers list.
    #[error("untrusted issuer")]
    UntrustedIssuer,

    /// A required claim is absent from the token.
    #[error("missing claim: {0}")]
    MissingClaim(String),

    /// The `sub` claim is not a valid UUID.
    #[error("invalid subject id")]
    InvalidSubject,

    /// The JWT's `kid` was not found in the JWKS, even after a forced refresh.
    #[error("kid not found")]
    KidNotFound,

    /// The JWT uses an unsupported or disallowed algorithm (e.g. `alg: none`).
    #[error("unsupported algorithm")]
    UnsupportedAlgorithm,

    /// The JWT `aud` claim does not match the expected audience.
    #[error("invalid audience")]
    InvalidAudience,

    /// The JOSE `typ` header does not match the issuer's required token type.
    #[error("invalid token type")]
    InvalidTokenType,

    /// The call never reached the `IdP`: the local HTTP client refused it or
    /// could not build or route it (bad URL, proxy credentials rejected).
    /// Not an `IdP` failure: it does not count against the circuit breaker.
    #[error("HTTP client unavailable: {0}")]
    HttpClientUnavailable(String),

    /// Oidc (or OIDC Discovery / JWKS endpoint) is unreachable.
    #[error("identity provider unreachable")]
    IdpUnreachable,

    /// S2S token endpoint returned a non-successful response status.
    #[error("token endpoint returned unsuccessful status: {0}")]
    TokenEndpointUnsuccessfulStatus(u16),

    /// S2S token endpoint response could not be parsed.
    #[error("token response parse failed")]
    TokenResponseParseFailed,

    /// S2S token endpoint returned an empty or non-Bearer token.
    #[error("token response unusable")]
    TokenResponseUnusable,

    /// S2S token endpoint refused the request for a reason that is not about
    /// the credentials (`invalid_request`, `unsupported_grant_type`, unknown).
    #[error("token endpoint refused the request")]
    TokenEndpointRefused,

    /// The tenant claim is not a UUID.
    #[error("invalid tenant_id")]
    InvalidTenant,

    /// Mapped claims could not form a security context.
    #[error("security context could not be built")]
    SecurityContextBuild,

    /// The JWT `exp` has no RFC 3339 form (year above 9999).
    #[error("token expiry out of range")]
    UnrepresentableExpiry,

    /// S2S token endpoint is not configured.
    #[error("token endpoint not configured")]
    TokenEndpointNotConfigured,
}

impl AuthNError {
    /// Returns true when this error indicates IdP/connectivity degradation.
    #[must_use]
    pub fn is_idp_failure(&self) -> bool {
        matches!(self, Self::IdpUnreachable)
    }
}

impl AuthNError {
    /// The answer to `authenticate`: a rejection reason for a token that is
    /// not acceptable, an error when the check could not be made.
    ///
    /// # Errors
    ///
    /// `ServiceUnavailable` for connectivity failures, `Internal` otherwise.
    pub fn inbound(self) -> Result<RejectionReason, CanonicalError> {
        match self {
            Self::TokenExpired => Ok(RejectionReason::Expired),
            Self::MissingClaim(claim) => {
                log_missing_claim(&claim);
                Ok(RejectionReason::Invalid)
            }
            Self::SignatureInvalid
            | Self::UnsupportedTokenFormat
            | Self::UntrustedIssuer
            | Self::InvalidSubject
            | Self::InvalidTenant
            | Self::KidNotFound
            | Self::UnsupportedAlgorithm
            | Self::InvalidAudience
            | Self::InvalidTokenType
            | Self::UnrepresentableExpiry => Ok(RejectionReason::Invalid),
            // Listed, not a wildcard: a new variant must be classified.
            other @ (Self::CryptoUnavailable(_)
            | Self::HttpClientUnavailable(_)
            | Self::IdpUnreachable
            | Self::TokenEndpointUnsuccessfulStatus(_)
            | Self::TokenResponseParseFailed
            | Self::TokenResponseUnusable
            | Self::TokenEndpointRefused
            | Self::SecurityContextBuild
            | Self::TokenEndpointNotConfigured) => Err(other.exchange()),
        }
    }

    /// The error of a client-credentials exchange. A token the `IdP` issued
    /// that fails validation is the `IdP`'s fault, not the caller's: `Internal`.
    #[must_use]
    pub fn exchange(self) -> CanonicalError {
        match self {
            Self::IdpUnreachable | Self::CryptoUnavailable(_) | Self::HttpClientUnavailable(_) => {
                CanonicalError::service_unavailable()
                    .with_detail("the identity provider is unavailable")
                    .create()
            }
            Self::SignatureInvalid
            | Self::UnsupportedTokenFormat
            | Self::TokenExpired
            | Self::UntrustedIssuer
            | Self::MissingClaim(_)
            | Self::InvalidSubject
            | Self::KidNotFound
            | Self::UnsupportedAlgorithm
            | Self::InvalidAudience
            | Self::InvalidTokenType
            | Self::TokenEndpointUnsuccessfulStatus(_)
            | Self::TokenResponseParseFailed
            | Self::TokenResponseUnusable
            | Self::TokenEndpointRefused
            | Self::InvalidTenant
            | Self::SecurityContextBuild
            | Self::UnrepresentableExpiry
            | Self::TokenEndpointNotConfigured => {
                CanonicalError::internal("the identity provider returned an unusable answer")
                    .create()
            }
        }
    }

    /// The stable metric label of this error.
    #[must_use]
    pub fn metric_label(&self) -> &'static str {
        match self {
            Self::IdpUnreachable | Self::CryptoUnavailable(_) | Self::HttpClientUnavailable(_) => {
                "service_unavailable"
            }
            Self::TokenEndpointUnsuccessfulStatus(_)
            | Self::TokenResponseParseFailed
            | Self::TokenResponseUnusable
            | Self::TokenEndpointRefused
            | Self::TokenEndpointNotConfigured => "token_acquisition_failed",
            // The claims were accepted; the plugin could not use them.
            Self::SecurityContextBuild => "internal",
            Self::SignatureInvalid
            | Self::UnsupportedTokenFormat
            | Self::TokenExpired
            | Self::UntrustedIssuer
            | Self::MissingClaim(_)
            | Self::InvalidSubject
            | Self::KidNotFound
            | Self::UnsupportedAlgorithm
            | Self::InvalidAudience
            | Self::InvalidTokenType
            | Self::InvalidTenant
            | Self::UnrepresentableExpiry => "unauthorized",
        }
    }
}

fn log_missing_claim(claim: &str) {
    debug!(claim = %claim, "OIDC token missing required claim");
}

#[cfg(test)]
#[path = "error_tests.rs"]
mod error_tests;
