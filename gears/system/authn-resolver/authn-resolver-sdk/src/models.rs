//! Requests, results and outcomes of the `AuthN` resolver contracts.
//!
//! Every type here is `#[non_exhaustive]` with public constructors, so fields
//! can be added later without breaking callers. Secrets travel only in
//! [`WireSecret`], whose `Debug` is redacted; types that hold one have a
//! hand-written `Debug` that names the field without its value.
//!
//! The JSON forms are the wire format of the REST projection and are frozen by
//! golden tests: a "no" is an outcome (`"outcome": "rejected"`), never an error.

use std::fmt;
use std::time::Duration;

use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use time::UtcDateTime;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::error::Rejection;
use crate::scopes::ScopeSet;

/// A secret (bearer token, client secret, issued access token) on the wire.
///
/// Serialized as a plain JSON string (`string` in `OpenAPI`); `Debug` prints
/// `WireSecret([REDACTED])`. Read the value with [`Self::expose_secret`] only
/// where it is sent or verified.
#[derive(Clone)]
pub struct WireSecret(SecretString);

impl WireSecret {
    /// Wrap a secret.
    #[must_use]
    pub fn new(secret: impl Into<SecretString>) -> Self {
        Self(secret.into())
    }

    /// The secret value. Never log or format it.
    #[must_use]
    pub fn expose_secret(&self) -> &str {
        self.0.expose_secret()
    }

    /// The secret as a [`SecretString`].
    #[must_use]
    pub fn as_secret(&self) -> &SecretString {
        &self.0
    }

    /// Whether the value is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.expose_secret().is_empty()
    }

    /// Whether both hold the same value, compared in constant time.
    #[must_use]
    pub fn same_as(&self, other: &Self) -> bool {
        toolkit_security::crypto::constant_time_eq(
            self.expose_secret().as_bytes(),
            other.expose_secret().as_bytes(),
        )
    }
}

impl From<SecretString> for WireSecret {
    fn from(secret: SecretString) -> Self {
        Self(secret)
    }
}

impl From<String> for WireSecret {
    fn from(secret: String) -> Self {
        Self(SecretString::from(secret))
    }
}

impl From<&str> for WireSecret {
    fn from(secret: &str) -> Self {
        Self(SecretString::from(secret.to_owned()))
    }
}

impl From<WireSecret> for SecretString {
    fn from(secret: WireSecret) -> Self {
        secret.0
    }
}

impl fmt::Debug for WireSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WireSecret([REDACTED])")
    }
}

impl Serialize for WireSecret {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.expose_secret())
    }
}

impl<'de> Deserialize<'de> for WireSecret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::from)
    }
}

/// SHA-256 of an access token's exact bytes (no `Bearer ` prefix, no
/// trimming, no re-encoding), for comparing tokens without sending them.
///
/// Wire form: exactly 43 canonical unpadded base64url characters (the encoding
/// of `DPoP` `ath`, RFC 9449 §4.2), decoded strictly; a malformed value is
/// refused without being echoed. `Debug` prints `TokenSha256([REDACTED])`;
/// never log a digest. Equality is compared in constant time.
#[derive(Clone, Copy)]
pub struct TokenSha256([u8; 32]);

impl TokenSha256 {
    /// Length of the wire form.
    const WIRE_LEN: usize = 43;

    /// The digest of `token`, taken over its exact bytes.
    #[must_use]
    pub fn of(token: &str) -> Self {
        Self(toolkit_security::crypto::hash::Sha256::digest(
            token.as_bytes(),
        ))
    }
}

impl PartialEq for TokenSha256 {
    fn eq(&self, other: &Self) -> bool {
        toolkit_security::crypto::constant_time_eq(&self.0, &other.0)
    }
}

impl Eq for TokenSha256 {}

impl fmt::Debug for TokenSha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TokenSha256([REDACTED])")
    }
}

impl Serialize for TokenSha256 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use base64::Engine as _;
        serializer.serialize_str(&base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(self.0))
    }
}

impl<'de> Deserialize<'de> for TokenSha256 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use base64::Engine as _;
        // Fixed messages: the value is never echoed.
        let malformed =
            || serde::de::Error::custom("expected 43 unpadded base64url characters (SHA-256)");
        let text = String::deserialize(deserializer).map_err(|_| malformed())?;
        if text.len() != Self::WIRE_LEN {
            return Err(malformed());
        }
        // The engine refuses padding and non-zero unused trailing bits.
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(text.as_bytes())
            .map_err(|_| malformed())?;
        <[u8; 32]>::try_from(bytes.as_slice())
            .map(Self)
            .map_err(|_| malformed())
    }
}

/// Request to validate a bearer token. `Debug` omits the token.
#[derive(Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[non_exhaustive]
pub struct AuthenticationRequest {
    /// The raw bearer token, without the `Bearer ` prefix.
    #[schema(value_type = String)]
    pub bearer_token: WireSecret,
    /// Re-run credential validation, bypassing result reuse in the SDK and the
    /// plugin. Discovery and JWKS keep their own freshness policies: this is
    /// not an online revocation check — a stateless JWT revoked at the `IdP`
    /// keeps passing until its `exp`.
    #[serde(default)]
    #[schema(default = false)]
    pub fresh: bool,
}

impl AuthenticationRequest {
    /// Validate `bearer_token`, allowing a result the plugin permitted to be reused.
    #[must_use]
    pub fn new(bearer_token: impl Into<WireSecret>) -> Self {
        Self {
            bearer_token: bearer_token.into(),
            fresh: false,
        }
    }

    /// Require a fresh validation (step-up, retry after a downstream rejection).
    #[must_use]
    pub fn with_fresh(mut self, fresh: bool) -> Self {
        self.fresh = fresh;
        self
    }

    /// Whether the token breaks the contract's bearer rule: longer than
    /// [`MAX_PRESENTED_TOKEN_BYTES`], or holding a C0 control byte
    /// (`0x00`-`0x1F`). Such a token is `Rejected(Invalid)` by the resolver and by the
    /// SDK's REST clients before any plugin call, cache admission or RPC. An
    /// empty token does not break it: it is refused as `InvalidArgument`.
    #[must_use]
    pub fn breaks_bearer_rule(&self) -> bool {
        let token = self.bearer_token.expose_secret().as_bytes();
        token.len() > MAX_PRESENTED_TOKEN_BYTES || token.iter().any(|&byte| byte < 0x20)
    }
}

/// The longest presented bearer token the contract accepts: 16 KiB, in bytes.
pub const MAX_PRESENTED_TOKEN_BYTES: usize = 16 * 1024;

/// Bytes of the largest compact JSON of an [`AuthenticationRequest`] around
/// its token: `{"bearer_token":"","fresh":false}`.
pub const AUTHENTICATION_REQUEST_ENVELOPE_BYTES: usize =
    r#"{"bearer_token":"","fresh":false}"#.len();

/// The largest compact JSON body of an [`AuthenticationRequest`] whose token
/// passes [`AuthenticationRequest::breaks_bearer_rule`], 32 801 bytes: without
/// C0 control bytes a token byte escapes to at most two (`"` and `\\`), so
/// twice the token cap plus the envelope. The bound is for the SDK clients'
/// encoding (`serde_json` escapes only `"`, `\\` and C0 bytes); a client that
/// escapes non-ASCII as `\uXXXX` can exceed it. A resolver serving REST must
/// accept a body this large.
pub const MAX_AUTHENTICATION_REQUEST_BYTES: usize =
    2 * MAX_PRESENTED_TOKEN_BYTES + AUTHENTICATION_REQUEST_ENVELOPE_BYTES;

impl fmt::Debug for AuthenticationRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthenticationRequest")
            .field("bearer_token", &self.bearer_token)
            .field("fresh", &self.fresh)
            .finish_non_exhaustive()
    }
}

/// Request to exchange `OAuth2` client credentials (`client_credentials`
/// grant). `Debug` omits the secret and the digest.
#[derive(Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[non_exhaustive]
pub struct ClientCredentialsRequest {
    /// `OAuth2` client identifier.
    pub client_id: String,
    /// `OAuth2` client secret.
    #[schema(value_type = String)]
    pub client_secret: WireSecret,
    /// Scopes to request; `None` asks for the `IdP`'s defaults. An empty array
    /// on the wire is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Vec<String>>, min_items = 1)]
    pub scopes: Option<ScopeSet>,
    /// Obtain a new token, bypassing caches (subject to the SDK's S2S backoff).
    /// [`Self::replace_if_token_sha256`] takes precedence over this flag.
    #[serde(default)]
    #[schema(default = false)]
    pub fresh: bool,
    /// SHA-256 of the bearer the caller wants to replace. For the same credentials
    /// and scopes, reuse a live cached token if its digest differs. Otherwise
    /// attempt issuance.
    ///
    /// The SDK's S2S backoff applies. This condition takes precedence over
    /// [`Self::fresh`]. The `IdP` may issue identical token bytes. The digest is
    /// excluded from the cache key and must never appear in diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(
        value_type = Option<String>,
        min_length = 43,
        max_length = 43,
        pattern = "^[A-Za-z0-9_-]{43}$"
    )]
    pub replace_if_token_sha256: Option<TokenSha256>,
}

impl ClientCredentialsRequest {
    /// Exchange `client_id` / `client_secret` for the `IdP`'s default scopes.
    #[must_use]
    pub fn new(client_id: impl Into<String>, client_secret: impl Into<WireSecret>) -> Self {
        Self {
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            scopes: None,
            fresh: false,
            replace_if_token_sha256: None,
        }
    }

    /// Request `scopes` instead of the `IdP`'s defaults.
    #[must_use]
    pub fn with_scopes(mut self, scopes: Option<ScopeSet>) -> Self {
        self.scopes = scopes;
        self
    }

    /// Require a new token, bypassing caches.
    #[must_use]
    pub fn with_fresh(mut self, fresh: bool) -> Self {
        self.fresh = fresh;
        self
    }

    /// Ask for a replacement of `token` (compare-and-refresh), e.g. one a
    /// downstream service refused: a different live token comes back if one
    /// is held, otherwise a new one is issued. Sends only the digest of the
    /// exact bytes of `token`, never the token.
    #[must_use]
    pub fn replacing(mut self, token: &SecretString) -> Self {
        self.replace_if_token_sha256 = Some(TokenSha256::of(token.expose_secret()));
        self
    }
}

impl fmt::Debug for ClientCredentialsRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientCredentialsRequest")
            .field("client_id", &self.client_id)
            .field("client_secret", &self.client_secret)
            .field("scopes", &self.scopes)
            .field("fresh", &self.fresh)
            .field("replace_if_token_sha256", &self.replace_if_token_sha256)
            .finish_non_exhaustive()
    }
}

/// How long a successful result may be reused, decided by the plugin.
///
/// The plugin is the only layer that knows whether its check sees revocation
/// (stateless JWT vs a stateful lookup) and how long a token without `exp`
/// lives. Every layer above may shorten the reuse but never extend it, and
/// `expires_at` bounds it in any case.
///
/// **Plugins and caching.** A `CachePolicy` is the plugin's permission for the
/// SDK to reuse a result, independent of whether the plugin stores it. A plugin
/// may cache and need not: without a cache it runs the operation on every call
/// that reaches it, and in-process consumers have no SDK cache, so an expensive
/// operation (introspection, a token endpoint) then runs on every in-process
/// call. A plugin that caches returns the *remaining* lifetime on a hit,
/// bypasses its cache for `fresh`, and applies compare-and-refresh for
/// [`ClientCredentialsRequest::replace_if_token_sha256`]. Renewal ahead of expiry
/// is the SDK's job; a plugin needs no background work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "ReadCachePolicy", into = "WireCachePolicy")]
#[non_exhaustive]
pub enum CachePolicy {
    /// Do not reuse the result.
    NoStore,
    /// Reuse for at most the given remaining lifetime, counted from when the
    /// response was produced.
    MaxAge(Duration),
}

/// Wire form of [`CachePolicy`]: `{"mode": "no-store"}` or
/// `{"mode": "max-age", "max_age_ms": N}`.
///
/// Milliseconds are rounded down and saturate at `u64::MAX`. When a
/// [`CachePolicy`] is read, a `mode` the client does not know is read as
/// `no-store`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(tag = "mode", rename_all = "kebab-case")]
#[non_exhaustive]
pub enum WireCachePolicy {
    /// Do not reuse the result.
    NoStore,
    /// Reuse for at most `max_age_ms` milliseconds.
    MaxAge {
        /// Remaining lifetime in milliseconds at response time.
        max_age_ms: u64,
    },
}

/// What [`CachePolicy`] is read from: the wire form plus any unknown mode.
#[derive(Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case")]
enum ReadCachePolicy {
    NoStore,
    MaxAge {
        max_age_ms: u64,
    },
    #[serde(other)]
    Unknown,
}

impl From<ReadCachePolicy> for CachePolicy {
    fn from(wire: ReadCachePolicy) -> Self {
        match wire {
            ReadCachePolicy::MaxAge { max_age_ms } => {
                Self::MaxAge(Duration::from_millis(max_age_ms))
            }
            ReadCachePolicy::NoStore | ReadCachePolicy::Unknown => Self::NoStore,
        }
    }
}

impl From<CachePolicy> for WireCachePolicy {
    fn from(policy: CachePolicy) -> Self {
        match policy {
            CachePolicy::NoStore => Self::NoStore,
            CachePolicy::MaxAge(remaining) => Self::MaxAge {
                max_age_ms: u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX),
            },
        }
    }
}

/// The identity a successful result carries, without the bearer token.
///
/// The wire form of a [`SecurityContext`]: the bearer is never sent back over
/// the network; the SDK inserts it when it builds the context
/// ([`AuthenticationResult::security_context`],
/// [`ClientCredentialsResult::security_context`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[non_exhaustive]
pub struct WireSecurityContext {
    /// The authenticated subject.
    pub subject_id: Uuid,
    /// Subject classification, e.g. `user` or `service`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_type: Option<String>,
    /// The subject's home tenant.
    pub subject_tenant_id: Uuid,
    /// Granted capability scopes: `[]` grants nothing, `["*"]` is unrestricted.
    pub token_scopes: Vec<String>,
    /// When the credential behind the result expires (RFC 3339 UTC); absent
    /// when unknown. An upper bound: revocation can come earlier.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "toolkit_security::rfc3339::option"
    )]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub expires_at: Option<UtcDateTime>,
}

impl WireSecurityContext {
    /// An identity with no subject type and unknown expiry.
    #[must_use]
    pub fn new(subject_id: Uuid, subject_tenant_id: Uuid, token_scopes: Vec<String>) -> Self {
        Self {
            subject_id,
            subject_type: None,
            subject_tenant_id,
            token_scopes,
            expires_at: None,
        }
    }

    /// Set the subject type.
    #[must_use]
    pub fn with_subject_type(mut self, subject_type: impl Into<String>) -> Self {
        self.subject_type = Some(subject_type.into());
        self
    }

    /// Set the credential expiry.
    #[must_use]
    pub fn with_expires_at(mut self, expires_at: UtcDateTime) -> Self {
        self.expires_at = Some(expires_at);
        self
    }

    /// The identity of `ctx`, without its bearer.
    #[must_use]
    pub fn from_security_context(ctx: &SecurityContext) -> Self {
        Self {
            subject_id: ctx.subject_id(),
            subject_type: ctx.subject_type().map(str::to_owned),
            subject_tenant_id: ctx.subject_tenant_id(),
            token_scopes: ctx.token_scopes().to_vec(),
            expires_at: ctx.expires_at(),
        }
    }

    /// Whether this identity is usable as a success: neither id is nil (a nil
    /// id is how an anonymous context is represented).
    #[must_use]
    pub fn is_usable(&self) -> bool {
        !self.subject_id.is_nil() && !self.subject_tenant_id.is_nil()
    }

    /// Build the [`SecurityContext`] carrying `bearer`.
    ///
    /// # Errors
    ///
    /// `Internal` when a subject or tenant id is nil (a success must never turn
    /// into an anonymous context) or the expiry has no RFC 3339 form. The
    /// error names neither the ids nor the bearer.
    pub fn to_security_context(
        &self,
        bearer: Option<&SecretString>,
    ) -> Result<SecurityContext, CanonicalError> {
        if !self.is_usable() {
            return Err(CanonicalError::internal(
                "authn result carries a nil subject or tenant id",
            )
            .create());
        }
        let mut builder = SecurityContext::builder()
            .subject_id(self.subject_id)
            .subject_tenant_id(self.subject_tenant_id)
            .token_scopes(self.token_scopes.clone());
        if let Some(subject_type) = &self.subject_type {
            builder = builder.subject_type(subject_type);
        }
        if let Some(expires_at) = self.expires_at {
            builder = builder.expires_at(expires_at);
        }
        if let Some(bearer) = bearer {
            builder = builder.bearer_token(bearer.clone());
        }
        builder.build().map_err(|_| {
            CanonicalError::internal("authn result carries an unusable security context").create()
        })
    }
}

/// A token the plugin accepted.
#[derive(Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[non_exhaustive]
pub struct AuthenticationResult {
    /// The authenticated identity.
    pub security_context: WireSecurityContext,
    /// How long this result may be reused.
    #[schema(value_type = WireCachePolicy)]
    pub cache: CachePolicy,
    /// Set when the plugin exchanged the presented credential (for example a
    /// future API key) for an access token: this token, not the presented one,
    /// travels downstream. Every current plugin leaves it `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub access_token: Option<WireSecret>,
}

impl AuthenticationResult {
    /// An accepted token without an exchanged access token.
    #[must_use]
    pub fn new(security_context: WireSecurityContext, cache: CachePolicy) -> Self {
        Self {
            security_context,
            cache,
            access_token: None,
        }
    }

    /// Carry the access token the plugin exchanged the presented credential for.
    #[must_use]
    pub fn with_access_token(mut self, access_token: impl Into<WireSecret>) -> Self {
        self.access_token = Some(access_token.into());
        self
    }

    /// The [`SecurityContext`] for this result: its bearer is
    /// [`Self::access_token`] when present, otherwise `presented`.
    ///
    /// # Errors
    ///
    /// See [`WireSecurityContext::to_security_context`].
    pub fn security_context(
        &self,
        presented: &SecretString,
    ) -> Result<SecurityContext, CanonicalError> {
        let bearer = self
            .access_token
            .as_ref()
            .map_or(presented, WireSecret::as_secret);
        self.security_context.to_security_context(Some(bearer))
    }
}

impl fmt::Debug for AuthenticationResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthenticationResult")
            .field("security_context", &self.security_context)
            .field("cache", &self.cache)
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish_non_exhaustive()
    }
}

/// Client credentials the `IdP` accepted.
#[derive(Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[non_exhaustive]
pub struct ClientCredentialsResult {
    /// The identity of the issued token.
    pub security_context: WireSecurityContext,
    /// How long this result may be reused.
    #[schema(value_type = WireCachePolicy)]
    pub cache: CachePolicy,
    /// The issued access token; absent when the plugin issues none (static
    /// plugin without a configured bearer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub access_token: Option<WireSecret>,
}

impl ClientCredentialsResult {
    /// An issued result without an access token.
    #[must_use]
    pub fn new(security_context: WireSecurityContext, cache: CachePolicy) -> Self {
        Self {
            security_context,
            cache,
            access_token: None,
        }
    }

    /// Carry the issued access token.
    #[must_use]
    pub fn with_access_token(mut self, access_token: impl Into<WireSecret>) -> Self {
        self.access_token = Some(access_token.into());
        self
    }

    /// The [`SecurityContext`] for this result, with the issued access token as
    /// its bearer (none when no token was issued).
    ///
    /// # Errors
    ///
    /// See [`WireSecurityContext::to_security_context`].
    pub fn security_context(&self) -> Result<SecurityContext, CanonicalError> {
        self.security_context
            .to_security_context(self.access_token.as_ref().map(WireSecret::as_secret))
    }
}

impl fmt::Debug for ClientCredentialsResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientCredentialsResult")
            .field("security_context", &self.security_context)
            .field("cache", &self.cache)
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish_non_exhaustive()
    }
}

/// Outcome of `authenticate`: accepted or rejected. A rejection is an answer,
/// not an error.
///
/// Wire: tag field `outcome` = `authenticated` / `rejected`. An `outcome` the
/// client does not know fails to deserialize (an `Internal` error, never a
/// success).
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
#[non_exhaustive]
pub enum AuthenticationOutcome {
    /// The token is valid.
    Authenticated(AuthenticationResult),
    /// The token is not accepted.
    Rejected(Rejection),
}

impl AuthenticationOutcome {
    /// The result, or `Unauthenticated` for a rejection — for in-process
    /// consumers that prefer `?`. That error never crosses the network.
    ///
    /// # Errors
    ///
    /// `Unauthenticated` when the token was rejected.
    pub fn into_result(self) -> Result<AuthenticationResult, CanonicalError> {
        match self {
            Self::Authenticated(result) => Ok(result),
            Self::Rejected(rejection) => Err(rejection.into_canonical()),
        }
    }
}

/// Outcome of `exchange_client_credentials`: issued or rejected. A rejection
/// is an answer, not an error.
///
/// Wire: tag field `outcome` = `issued` / `rejected`.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ClientCredentialsOutcome {
    /// A token was issued.
    Issued(ClientCredentialsResult),
    /// The `IdP` refused the credentials.
    Rejected(Rejection),
}

impl ClientCredentialsOutcome {
    /// The result, or `Unauthenticated` for a rejection — for in-process
    /// consumers that prefer `?`. That error never crosses the network.
    ///
    /// # Errors
    ///
    /// `Unauthenticated` when the credentials were rejected.
    pub fn into_result(self) -> Result<ClientCredentialsResult, CanonicalError> {
        match self {
            Self::Issued(result) => Ok(result),
            Self::Rejected(rejection) => Err(rejection.into_canonical()),
        }
    }
}

#[cfg(feature = "rest-server")]
mod api_dto_markers {
    //! Tag traits `OperationBuilder` requires of request/response bodies.
    use toolkit::api::api_dto::{RequestApiDto, ResponseApiDto};

    impl RequestApiDto for super::AuthenticationRequest {}
    impl RequestApiDto for super::ClientCredentialsRequest {}
    impl ResponseApiDto for super::AuthenticationOutcome {}
    impl ResponseApiDto for super::ClientCredentialsOutcome {}
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "models_tests.rs"]
mod models_tests;
