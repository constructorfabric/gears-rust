//! Rejections: the "no" answers of the `AuthN` resolver.
//!
//! A rejected token or rejected client credentials are an outcome
//! (`Ok(…::Rejected)`), never a `CanonicalError`: an error means only that the
//! call failed. Classification of errors is by category, never by text.

use serde::{Deserialize, Serialize};
use toolkit_canonical_errors::CanonicalError;

/// Why a token or client credentials were rejected. No diagnostic text: the
/// reason does not disclose more than the category, so it does not help probing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
#[non_exhaustive]
pub struct Rejection {
    /// The reason.
    pub reason: RejectionReason,
}

impl Rejection {
    /// A rejection for `reason`.
    #[must_use]
    pub fn new(reason: RejectionReason) -> Self {
        Self { reason }
    }

    /// `Unauthenticated`, for in-process consumers that turn a rejection into
    /// an error with `into_result`. It never crosses the network.
    #[must_use]
    pub fn into_canonical(self) -> CanonicalError {
        CanonicalError::unauthenticated()
            .with_reason(self.reason.as_str())
            .create()
    }
}

/// The reason of a [`Rejection`]. Wire: `snake_case`; a value this client does
/// not know is read as [`RejectionReason::Unknown`], still a rejection.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RejectionReason {
    /// `authenticate`: the token is not valid (signature, issuer, audience,
    /// format, revoked).
    Invalid,
    /// `authenticate`: the token has expired.
    Expired,
    /// Exchange: wrong `client_id` / `client_secret` (RFC 6749 §5.2 `invalid_client`).
    InvalidClient,
    /// Exchange: a requested scope is not allowed (`invalid_scope`).
    InvalidScope,
    /// Exchange: the client may not use this grant (`unauthorized_client`).
    UnauthorizedClient,
    /// A reason this client does not know. Still a rejection.
    #[serde(other)]
    Unknown,
}

impl RejectionReason {
    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Invalid => "invalid",
            Self::Expired => "expired",
            Self::InvalidClient => "invalid_client",
            Self::InvalidScope => "invalid_scope",
            Self::UnauthorizedClient => "unauthorized_client",
            Self::Unknown => "unknown",
        }
    }
}
