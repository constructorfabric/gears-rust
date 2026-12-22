//! `AuthN` requests, results and outcomes. Public constructors let
//! `#[non_exhaustive]` models gain fields without breaking callers.
//! [`WireSecret`] and its containers redact secrets in `Debug`.
//! Golden tests pin the REST JSON format.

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
    /// Revalidate without SDK or plugin result reuse. Discovery and JWKS
    /// retain their own caches, so a revoked stateless JWT can pass until `exp`.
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

    /// True for tokens over [`MAX_PRESENTED_TOKEN_BYTES`] or containing C0
    /// bytes (`0x00`–`0x1F`). The resolver and REST clients reject these as
    /// `Rejected(Invalid)` before caching, RPC or plugin dispatch. Empty
    /// tokens fail separately with `InvalidArgument`.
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

/// REST must accept the largest valid SDK-encoded [`AuthenticationRequest`]
/// (32 801 bytes). [`AuthenticationRequest::breaks_bearer_rule`] excludes C0
/// bytes, so `serde_json` at most doubles the token size by escaping `"` and
/// `\\`. Other encoders may exceed this bound by escaping Unicode as `\uXXXX`.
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
    /// Bypass stored results even without a previous token, for example after
    /// a change to the client's grants. A replacement could reuse a different
    /// token issued before the change. S2S backoff still applies. This request
    /// can join an issuance already in progress, so claims may be unchanged.
    /// [`Self::replace_if_token_sha256`] takes precedence over this flag.
    #[serde(default)]
    #[schema(default = false)]
    pub fresh: bool,
    /// SHA-256 of the token to replace. For the same credentials and scopes,
    /// reuse a live token with a different digest or request issuance, subject
    /// to S2S backoff. This overrides [`Self::fresh`]. The `IdP` may reissue
    /// identical bytes. Keep the digest out of cache keys and diagnostics.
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

    /// Set [`Self::fresh`] to bypass stored tokens at every layer.
    /// A [`Self::replacing`] request takes precedence.
    #[must_use]
    pub fn with_fresh(mut self, fresh: bool) -> Self {
        self.fresh = fresh;
        self
    }

    /// Ask for a replacement of `token`, e.g. one a downstream service refused
    /// (see [`Self::replace_if_token_sha256`]). Sends only the digest of the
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
            .field(
                "client_id",
                &crate::client_id::DebugClientId(&self.client_id),
            )
            .field("client_secret", &self.client_secret)
            .field("scopes", &self.scopes)
            .field("fresh", &self.fresh)
            .field("replace_if_token_sha256", &self.replace_if_token_sha256)
            .finish_non_exhaustive()
    }
}

/// The plugin sets the reuse limit because it knows how it checks revocation
/// and how long credentials without `exp` live. Callers may shorten this
/// limit and must respect `expires_at`.
///
/// This policy permits SDK reuse even if the plugin stores nothing. In-process
/// calls have no SDK cache, so only plugin caching avoids repeated introspection
/// or token issuance. On a hit, return the remaining lifetime. Bypass reuse for
/// `fresh` and honor [`ClientCredentialsRequest::replace_if_token_sha256`] for
/// conditional refresh. The SDK handles early renewal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "ReadCachePolicy", into = "WireCachePolicy")]
#[non_exhaustive]
pub enum CachePolicy {
    /// Do not reuse the result.
    #[default]
    NoStore,
    /// Reuse for at most the given remaining lifetime, counted from when the
    /// response was produced.
    MaxAge(Duration),
}

impl CachePolicy {
    /// Whether the result must not be reused.
    pub(crate) fn is_no_store(&self) -> bool {
        matches!(self, Self::NoStore)
    }
}

/// [`CachePolicy`] encodes as `{"mode": "no-store"}` or
/// `{"mode": "max-age", "max_age_ms": N}`. Milliseconds round down and
/// saturate at `u64::MAX`. Unknown modes decode as `no-store`.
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

/// Wire form of [`SecurityContext`] without the bearer. The SDK restores
/// it in [`AuthenticationResult::security_context`] or
/// [`ClientCredentialsResult::security_context`].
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
    /// travels downstream. When present it must be nonempty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, min_length = 1)]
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

    /// Refuse a malformed exchange before caching or building a context.
    pub(crate) fn checked_access_token(&self) -> Result<Option<&SecretString>, CanonicalError> {
        match &self.access_token {
            Some(token) if token.is_empty() => {
                Err(CanonicalError::internal("the AuthN resolver returned an empty token").create())
            }
            token => Ok(token.as_ref().map(WireSecret::as_secret)),
        }
    }

    /// The [`SecurityContext`] for this result: its bearer is
    /// [`Self::access_token`] when present, otherwise `presented`.
    ///
    /// # Errors
    ///
    /// An empty exchanged token or an invalid identity yields `Internal`.
    pub fn security_context(
        &self,
        presented: &SecretString,
    ) -> Result<SecurityContext, CanonicalError> {
        let bearer = self.checked_access_token()?.unwrap_or(presented);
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
    /// The nonempty bearer issued for subsequent service calls.
    #[schema(value_type = String, min_length = 1)]
    pub access_token: WireSecret,
}

impl ClientCredentialsResult {
    /// An issued service identity and its bearer.
    #[must_use]
    pub fn new(
        security_context: WireSecurityContext,
        cache: CachePolicy,
        access_token: impl Into<WireSecret>,
    ) -> Self {
        Self {
            security_context,
            cache,
            access_token: access_token.into(),
        }
    }

    /// Build the [`SecurityContext`] with the issued bearer.
    ///
    /// # Errors
    ///
    /// `Internal` if the token is empty or the identity cannot be converted.
    pub fn security_context(&self) -> Result<SecurityContext, CanonicalError> {
        if self.access_token.is_empty() {
            return Err(
                CanonicalError::internal("the AuthN resolver issued an empty token").create(),
            );
        }
        self.security_context
            .to_security_context(Some(self.access_token.as_secret()))
    }
}

impl fmt::Debug for ClientCredentialsResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientCredentialsResult")
            .field("security_context", &self.security_context)
            .field("cache", &self.cache)
            .field("access_token", &self.access_token)
            .finish_non_exhaustive()
    }
}

/// `authenticate` returns an `outcome` of `authenticated` or `rejected`.
/// Unknown tags fail deserialization with `Internal`.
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

/// `exchange_client_credentials` returns an `outcome` of `issued` or `rejected`.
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
