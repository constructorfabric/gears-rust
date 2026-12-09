use secrecy::SecretString;
use time::UtcDateTime;
use uuid::Uuid;

/// Error returned when `SecurityContextBuilder::build()` is called without
/// required fields, or with a value the context cannot carry.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SecurityContextBuildError {
    #[error(
        "subject_id is required - use SecurityContext::anonymous() for unauthenticated contexts"
    )]
    MissingSubjectId,
    #[error(
        "subject_tenant_id is required - use SecurityContext::anonymous() for unauthenticated contexts"
    )]
    MissingSubjectTenantId,
    /// `expires_at` is outside the years RFC 3339 can carry (`0..=9999`), so
    /// the context could not be serialized.
    #[error("expires_at must be within years 0..=9999 (RFC 3339)")]
    ExpiresAtOutOfRange,
}

/// `SecurityContext` encapsulates the security-related information for a request or operation.
///
/// Built by the `AuthN` Resolver during authentication and passed through the request lifecycle.
/// Gears use this context together with the `AuthZ` Resolver to obtain access scopes.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SecurityContext {
    /// Subject ID — the authenticated user, service, or system making the request.
    subject_id: Uuid,
    /// Subject type classification (e.g., "user", "service").
    subject_type: Option<String>,
    /// Subject's home tenant (from `AuthN`). Required — every authenticated
    /// subject belongs to a tenant.
    subject_tenant_id: Uuid,
    /// Token capability restrictions. `["*"]` means first-party / unrestricted.
    ///
    /// **Empty means no capability was granted, not unrestricted.** This field
    /// used to be documented the other way round — "treat as unrestricted for
    /// backward compatibility" — while the gateway enforcer did the opposite
    /// and fail-closed on an empty list. A consumer following the old wording
    /// would turn a context carrying no scopes into full access.
    ///
    /// Read it through [`SecurityContext::has_scope`] rather than inspecting
    /// the list, so the `["*"]` rule lives in one place.
    #[serde(default)]
    token_scopes: Vec<String>,
    /// The bearer for downstream calls and PDP forwarding: the presented token,
    /// or the access token the `AuthN` plugin exchanged it for. Never
    /// serialized/persisted.
    /// Wrapped in `SecretString` so `Debug` redacts the value automatically.
    #[serde(skip)]
    bearer_token: Option<SecretString>,
    /// When the verified or exchanged credential behind this context expires.
    ///
    /// The JWT `exp` or the `OAuth2` token deadline, never the lifetime of a
    /// long-lived `client_secret`. An upper bound: the credential can be revoked
    /// earlier. `None` means the expiry is unknown, not that it never expires.
    ///
    /// RFC 3339 UTC in JSON; `#[serde(default)]` keeps JSON written before the
    /// field existed readable. `x-secctx-bin` v1 does not carry it.
    #[serde(default, with = "crate::rfc3339::option")]
    expires_at: Option<UtcDateTime>,
}

impl SecurityContext {
    /// Create a new `SecurityContext` builder
    #[must_use]
    pub fn builder() -> SecurityContextBuilder {
        SecurityContextBuilder::default()
    }

    /// Create an anonymous `SecurityContext` with no tenant, subject, or permissions.
    ///
    /// Use this for unauthenticated / dev / auth-disabled contexts where no
    /// authenticated subject exists.
    #[must_use]
    pub fn anonymous() -> Self {
        Self {
            subject_id: Uuid::default(),
            subject_type: None,
            subject_tenant_id: Uuid::default(),
            token_scopes: Vec::new(),
            bearer_token: None,
            expires_at: None,
        }
    }

    /// A context decoded from a transport format that carries no bearer token
    /// and no expiry (`x-secctx-bin` v1). Nil ids are kept as they are: the
    /// codec reproduces what was encoded, anonymous contexts included.
    pub(crate) fn from_wire_parts(
        subject_id: Uuid,
        subject_type: Option<String>,
        subject_tenant_id: Uuid,
        token_scopes: Vec<String>,
    ) -> Self {
        Self {
            subject_id,
            subject_type,
            subject_tenant_id,
            token_scopes,
            bearer_token: None,
            expires_at: None,
        }
    }

    /// Get the subject ID (user, service, or system) associated with the security context
    #[must_use]
    pub fn subject_id(&self) -> Uuid {
        self.subject_id
    }

    /// Get the subject type classification (e.g., "user", "service").
    #[must_use]
    pub fn subject_type(&self) -> Option<&str> {
        self.subject_type.as_deref()
    }

    /// Get the subject's home tenant ID (from `AuthN` token).
    #[must_use]
    pub fn subject_tenant_id(&self) -> Uuid {
        self.subject_tenant_id
    }

    /// Get the token scopes. `["*"]` means first-party / unrestricted.
    #[must_use]
    pub fn token_scopes(&self) -> &[String] {
        &self.token_scopes
    }

    /// Whether this context has no authenticated subject.
    ///
    /// Anonymity is encoded as a nil `subject_id` / `subject_tenant_id`, the
    /// same fields a real subject uses, so there is nothing on the type that
    /// separates the two. Every consumer that cared was re-deriving this by
    /// hand — `ctx.subject_id().is_nil() || ctx.subject_tenant_id().is_nil()`,
    /// written out identically in the ledger and pricing gears — and a caller
    /// that forgets the check treats an unauthenticated request as a subject in
    /// the nil tenant.
    #[must_use]
    pub fn is_anonymous(&self) -> bool {
        self.subject_id.is_nil() || self.subject_tenant_id.is_nil()
    }

    /// Whether the token carries `scope`.
    ///
    /// The wildcard `"*"` satisfies every scope: it is what a first-party
    /// caller presents. An empty list satisfies none — it means no capability
    /// was granted, which is why this is the accessor to reason with rather
    /// than the raw list, where "empty" has repeatedly been read as its
    /// opposite.
    #[must_use]
    pub fn has_scope(&self, scope: &str) -> bool {
        self.token_scopes
            .iter()
            .any(|granted| granted == "*" || granted == scope)
    }

    /// Get the original bearer token (for PDP forwarding).
    #[must_use]
    pub fn bearer_token(&self) -> Option<&SecretString> {
        self.bearer_token.as_ref()
    }

    /// When the verified or exchanged credential behind this context expires.
    ///
    /// An upper bound: the credential can be revoked earlier. `None` means the
    /// expiry is unknown, not that the context never expires.
    #[must_use]
    pub fn expires_at(&self) -> Option<UtcDateTime> {
        self.expires_at
    }
}

/// Builds a [`SecurityContext`] field by field.
///
/// `subject_id` and `subject_tenant_id` are required; [`Self::build`] reports a
/// missing one rather than defaulting it, since a nil subject is how an
/// *anonymous* context is represented and silently producing one would turn a
/// wiring mistake into an unauthenticated caller. Use
/// [`SecurityContext::anonymous`] when that is what you actually mean.
///
/// `Debug` never renders the bearer token: the field holds a `SecretString`,
/// which redacts itself.
#[derive(Debug, Default)]
pub struct SecurityContextBuilder {
    subject_id: Option<Uuid>,
    subject_type: Option<String>,
    subject_tenant_id: Option<Uuid>,
    token_scopes: Vec<String>,
    bearer_token: Option<SecretString>,
    expires_at: Option<UtcDateTime>,
}

impl SecurityContextBuilder {
    /// Set the subject's unique id. Required.
    #[must_use]
    pub fn subject_id(mut self, subject_id: Uuid) -> Self {
        self.subject_id = Some(subject_id);
        self
    }

    /// Set the subject's classification, e.g. `"user"` or `"service"`.
    ///
    /// Optional to build, but it is the positive marker a real `AuthN` resolver
    /// always populates, so consumers use its absence to spot a context that
    /// never went through authentication.
    #[must_use]
    pub fn subject_type(mut self, subject_type: &str) -> Self {
        self.subject_type = Some(subject_type.to_owned());
        self
    }

    /// Set the subject's home tenant. Required.
    #[must_use]
    pub fn subject_tenant_id(mut self, subject_tenant_id: Uuid) -> Self {
        self.subject_tenant_id = Some(subject_tenant_id);
        self
    }

    /// Set the token's capability scopes.
    ///
    /// `["*"]` is first-party / unrestricted. See the field documentation on
    /// [`SecurityContext`] for what an empty list means.
    #[must_use]
    pub fn token_scopes(mut self, scopes: Vec<String>) -> Self {
        self.token_scopes = scopes;
        self
    }

    /// Carry the original bearer token, for forwarding to a policy decision
    /// point. Never serialized and never rendered by `Debug`.
    #[must_use]
    pub fn bearer_token(mut self, token: impl Into<SecretString>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }

    /// Set when the verified or exchanged credential expires.
    ///
    /// Use the credential's own expiry (JWT `exp`, `OAuth2` token deadline),
    /// never the lifetime of a long-lived `client_secret`. Callers convert where
    /// the value arises (`OffsetDateTime::checked_to_utc`,
    /// `UtcDateTime::from_unix_timestamp`); [`build`](Self::build) refuses a
    /// year outside `0..=9999`.
    #[must_use]
    pub fn expires_at(mut self, expires_at: UtcDateTime) -> Self {
        self.expires_at = Some(expires_at);
        self
    }

    /// Build the `SecurityContext`.
    ///
    /// # Errors
    ///
    /// Returns `SecurityContextBuildError` if `subject_id` or
    /// `subject_tenant_id` was not set. Use `SecurityContext::anonymous()`
    /// for contexts that intentionally have no authenticated subject.
    /// Returns [`SecurityContextBuildError::ExpiresAtOutOfRange`] if
    /// `expires_at` has no RFC 3339 form, so every context that builds
    /// serializes.
    pub fn build(self) -> Result<SecurityContext, SecurityContextBuildError> {
        let subject_id = self
            .subject_id
            .ok_or(SecurityContextBuildError::MissingSubjectId)?;
        let subject_tenant_id = self
            .subject_tenant_id
            .ok_or(SecurityContextBuildError::MissingSubjectTenantId)?;
        if self
            .expires_at
            .is_some_and(|expires_at| !crate::rfc3339::is_representable(expires_at))
        {
            return Err(SecurityContextBuildError::ExpiresAtOutOfRange);
        }
        Ok(SecurityContext {
            subject_id,
            subject_type: self.subject_type,
            subject_tenant_id,
            token_scopes: self.token_scopes,
            bearer_token: self.bearer_token,
            expires_at: self.expires_at,
        })
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "context_tests.rs"]
mod tests;
