//! Credential rejections return `Ok(…::Rejected)`. Classify call errors by category alone.

use serde::{Deserialize, Serialize};
use toolkit_canonical_errors::CanonicalError;

use crate::models::{CachePolicy, WireCachePolicy};

/// Why a token or client credentials were rejected. No diagnostic text: the
/// reason does not disclose more than the category, so it does not help probing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
#[non_exhaustive]
pub struct Rejection {
    /// The reason.
    pub reason: RejectionReason,
    /// Optional reuse permission for an inbound bearer rejection. Omission
    /// means `NoStore`. S2S rejections follow the exchange backoff only.
    #[serde(default, skip_serializing_if = "CachePolicy::is_no_store")]
    #[schema(value_type = WireCachePolicy)]
    pub cache: CachePolicy,
}

impl Rejection {
    /// A rejection for `reason`.
    #[must_use]
    pub fn new(reason: RejectionReason) -> Self {
        Self {
            reason,
            cache: CachePolicy::NoStore,
        }
    }

    /// Set how long the SDK may reuse this bearer rejection.
    #[must_use]
    pub fn with_cache(mut self, cache: CachePolicy) -> Self {
        self.cache = cache;
        self
    }

    /// This rejection as `Unauthenticated`, the error `into_result` returns.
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
