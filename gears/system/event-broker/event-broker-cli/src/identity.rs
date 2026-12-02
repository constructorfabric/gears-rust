//! The principal the CLI acts as.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use secrecy::SecretString;
use serde_json::Value;
use toolkit_security::{SecurityContext, SecurityContextBuildError};
use uuid::Uuid;

/// Where an [`Identity`] was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentitySource {
    /// The token's JWT payload, read locally with the context's claim names;
    /// nothing is verified.
    TokenClaims {
        /// The token's `iss` claim.
        issuer: String,
        /// The token's `exp` claim. Informational: expiry is never checked
        /// locally, the server refuses when it matters.
        expires_at: DateTime<Utc>,
    },
    /// The settings name the subject and tenant (an opaque token carries
    /// neither).
    Context,
}

/// The principal the CLI acts as. It only fills the [`SecurityContext`] the
/// SDK needs: the broker derives the caller from the bearer token, and the
/// subject and tenant here are never sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    subject: Uuid,
    tenant: Uuid,
    source: IdentitySource,
}

impl Identity {
    /// An identity named by the settings.
    #[must_use]
    pub const fn from_context(subject: Uuid, tenant: Uuid) -> Self {
        Self {
            subject,
            tenant,
            source: IdentitySource::Context,
        }
    }

    /// An identity read from a token's JWT payload.
    #[must_use]
    pub fn from_token_claims(claims: TokenClaims) -> Self {
        Self {
            subject: claims.subject,
            tenant: claims.tenant,
            source: IdentitySource::TokenClaims {
                issuer: claims.issuer,
                expires_at: claims.expires_at,
            },
        }
    }

    /// The subject id.
    #[must_use]
    pub const fn subject(&self) -> Uuid {
        self.subject
    }

    /// The subject's home tenant.
    #[must_use]
    pub const fn tenant(&self) -> Uuid {
        self.tenant
    }

    /// Where the identity was read from.
    #[must_use]
    pub const fn source(&self) -> &IdentitySource {
        &self.source
    }

    /// The security context for SDK calls, carrying `bearer` as the token to
    /// send.
    ///
    /// # Errors
    ///
    /// [`SecurityContextBuildError`] only if the builder's required fields
    /// were not set, a broken internal invariant: both are always set here.
    pub fn security_context(
        &self,
        bearer: SecretString,
    ) -> Result<SecurityContext, SecurityContextBuildError> {
        SecurityContext::builder()
            .subject_id(self.subject)
            .subject_tenant_id(self.tenant)
            .bearer_token(bearer)
            .build()
    }
}

/// The claims of one token's JWT payload, read locally with the claim names
/// a context gives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenClaims {
    subject: Uuid,
    tenant: Uuid,
    issuer: String,
    expires_at: DateTime<Utc>,
}

impl TokenClaims {
    /// The subject id.
    #[must_use]
    pub const fn subject(&self) -> Uuid {
        self.subject
    }

    /// The subject's home tenant.
    #[must_use]
    pub const fn tenant(&self) -> Uuid {
        self.tenant
    }

    /// The token's issuer.
    #[must_use]
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// When the token stops being valid; informational, never checked.
    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }
}

/// Why a token's JWT payload could not be read. No variant quotes the token.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TokenClaimsError {
    /// Not three base64url segments, or the payload is not a JSON object.
    #[error("the token is not a JWT")]
    NotJwt,
    #[error("the token has no {claim} claim")]
    MissingClaim { claim: String },
}

/// Reads the JWT payload of `token` with the claim names `subject_claim` and
/// `tenant_claim`: the subject and tenant ids, the issuer and the expiry.
/// Nothing is verified: no signature check, no network call. A claim that is
/// absent, or not the shape the identity needs, is refused like a missing
/// one, so a value never leaks into an error.
///
/// # Errors
///
/// [`TokenClaimsError::NotJwt`] when `token` is not a JWT, and
/// [`TokenClaimsError::MissingClaim`] naming the claim when a needed claim
/// is absent or unusable.
pub fn token_claims(
    token: &str,
    subject_claim: &str,
    tenant_claim: &str,
) -> Result<TokenClaims, TokenClaimsError> {
    let mut segments = token.split('.');
    let Some(payload) = (match (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) {
        (Some(_), Some(payload), Some(_), None) => Some(payload),
        _ => None,
    }) else {
        return Err(TokenClaimsError::NotJwt);
    };
    let decoded = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| TokenClaimsError::NotJwt)?;
    let payload: Value = serde_json::from_slice(&decoded).map_err(|_| TokenClaimsError::NotJwt)?;
    let Some(claims) = payload.as_object() else {
        return Err(TokenClaimsError::NotJwt);
    };
    Ok(TokenClaims {
        subject: claim_uuid(claims, subject_claim)?,
        tenant: claim_uuid(claims, tenant_claim)?,
        issuer: claim_text(claims, "iss")?,
        expires_at: claim_expiry(claims)?,
    })
}

fn missing(claim: &str) -> TokenClaimsError {
    TokenClaimsError::MissingClaim {
        claim: claim.to_owned(),
    }
}

fn claim_uuid(
    claims: &serde_json::Map<String, Value>,
    claim_name: &str,
) -> Result<Uuid, TokenClaimsError> {
    let Some(value) = claims.get(claim_name).and_then(Value::as_str) else {
        return Err(missing(claim_name));
    };
    Uuid::parse_str(value).map_err(|_| missing(claim_name))
}

fn claim_text(
    claims: &serde_json::Map<String, Value>,
    claim_name: &str,
) -> Result<String, TokenClaimsError> {
    let Some(value) = claims.get(claim_name).and_then(Value::as_str) else {
        return Err(missing(claim_name));
    };
    Ok(value.to_owned())
}

fn claim_expiry(
    claims: &serde_json::Map<String, Value>,
) -> Result<DateTime<Utc>, TokenClaimsError> {
    // Seconds since the epoch, written as a JSON integer; anything else
    // counts as a missing claim.
    let Some(seconds) = claims.get("exp").and_then(Value::as_i64) else {
        return Err(missing("exp"));
    };
    let Some(expires_at) = DateTime::from_timestamp(seconds, 0) else {
        return Err(missing("exp"));
    };
    Ok(expires_at)
}

#[cfg(test)]
#[path = "identity_tests.rs"]
mod tests;
