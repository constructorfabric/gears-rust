use oagw_sdk::reason::{timeout::TimeoutReason, unavailable::UnavailableReason};
use oagw_sdk::{field, reason};
use toolkit_macros::domain_model;
use uuid::Uuid;

use super::repo::RepositoryError;

/// The resource an authorization denial is reported on.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeniedOn {
    /// The proxy (`proxy:invoke`).
    Proxy,
    /// The upstream resource (management and ancestor binds).
    Upstream,
    /// The route resource (management).
    Route,
}

/// Whether a failed upstream exchange may have reached the upstream. Set
/// from the engine's error kind (or the step that failed) where the error
/// is raised; the REST mapping sends it as the `reason` of the 502, 503 or
/// 504.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dispatch {
    /// No byte of the request left the gateway in any attempt: no
    /// connection, a failed TLS handshake, or a failure before sending.
    /// Any method can be retried.
    NotSent,
    /// The request, or part of it, may have reached the upstream. Only an
    /// idempotent request can be retried.
    MaybeSent,
}

impl Dispatch {
    /// The reason for a 502 or 503 at this stage.
    #[must_use]
    pub fn unavailable_reason(self) -> UnavailableReason {
        match self {
            Self::NotSent => UnavailableReason::RequestNotSent,
            Self::MaybeSent => UnavailableReason::RequestMayHaveBeenSent,
        }
    }

    /// The reason for a 504 at this stage.
    #[must_use]
    pub fn timeout_reason(self) -> TimeoutReason {
        match self {
            Self::NotSent => TimeoutReason::RequestNotSent,
            Self::MaybeSent => TimeoutReason::RequestMayHaveBeenSent,
        }
    }
}

/// Domain-layer errors for OAGW control-plane and data-plane operations.
#[domain_model]
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum DomainError {
    /// The requested entity does not exist.
    #[error("{entity} not found: {id}")]
    NotFound {
        /// Kind of entity looked up (for example `upstream` or `route`).
        entity: &'static str,
        /// ID that was not found.
        id: Uuid,
    },

    /// A uniqueness constraint was violated.
    #[error("{entity} conflict on {resource}: {detail}")]
    Conflict {
        /// Kind of entity involved.
        entity: &'static str,
        /// Name of the conflicting resource (for example the alias).
        resource: String,
        /// Human-readable description of the conflict.
        detail: String,
    },

    /// A Management API or SDK write to an upstream or route provisioned
    /// from the types registry. Such a row changes only with its registry
    /// instance, at the next registry reconcile.
    #[error("{entity} {id} is managed by the types registry")]
    RegistryManaged {
        /// Kind of entity written (for example `upstream` or `route`).
        entity: &'static str,
        /// ID of the registry-managed entity.
        id: Uuid,
    },

    /// A conditional write expected another revision of the stored upstream
    /// or route; nothing was written.
    #[error("{entity} {id} is not at the expected revision")]
    RevisionMismatch {
        /// Kind of entity written (`upstream` or `route`).
        entity: &'static str,
        /// ID of the entity.
        id: Uuid,
    },

    /// The configuration a proxy call would use is not the one its expected
    /// revision names. Raised before the call has any effect.
    #[error("the configuration of '{alias}' changed since the expected revision was resolved")]
    ConfigurationChanged {
        /// Alias the request addressed.
        alias: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
    },

    /// The request failed validation.
    #[error("validation [{field}/{reason}]: {detail}")]
    Validation {
        /// Field path the violation is about (e.g. `"content-length"`,
        /// `"gts_id"`). Empty when the caller can't pin a single field —
        /// the REST mapping then emits the canonical `Format` variant
        /// instead of a misleading per-field violation.
        field: &'static str,
        /// Stable, machine-readable code for the violation
        /// (e.g. `"INVALID_GTS_FORMAT"`, `"WS_UPGRADE_REQUIRES_GET"`).
        reason: &'static str,
        /// Human-readable explanation of the failure.
        detail: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
    },

    /// The target upstream exists but is disabled.
    #[error("upstream '{alias}' is disabled")]
    UpstreamDisabled {
        /// Alias of the disabled upstream.
        alias: String,
    },

    /// Unexpected internal failure.
    #[error("internal: {message}")]
    Internal {
        /// Description of the failure (not necessarily safe to expose to clients).
        message: String,
    },

    /// A multi-endpoint upstream was called without a target host header.
    #[error("target host header required for multi-endpoint upstream")]
    MissingTargetHost {
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
    },

    /// The target host header is malformed.
    #[error("invalid target host header format")]
    InvalidTargetHost {
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
    },

    /// The target host header names a host that is not an endpoint of the upstream.
    #[error("{detail}")]
    UnknownTargetHost {
        /// Human-readable explanation of the failure.
        detail: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
    },

    /// Authentication towards the upstream failed.
    #[error("[{reason}] {detail}")]
    AuthenticationFailed {
        /// Stable, machine-readable subcategory of the failure
        /// (e.g. `"AUTH_PLUGIN_NOT_FOUND"`, `"AUTH_PLUGIN_FAILED"`,
        /// `"AUTH_PLUGIN_INTERNAL"`). Surfaces on the wire as the
        /// `unauthenticated.reason` field so clients can branch
        /// programmatically without parsing `detail`.
        reason: &'static str,
        /// Human-readable explanation of the failure.
        detail: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
    },

    /// The request or response body exceeds the allowed size.
    #[error("{detail}")]
    PayloadTooLarge {
        /// Human-readable explanation of the failure.
        detail: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
    },

    /// A rate limit was exceeded.
    #[error("{detail}")]
    RateLimitExceeded {
        /// Human-readable explanation of the failure.
        detail: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
        /// Seconds the caller should wait before retrying, when known.
        retry_after_secs: Option<u64>,
        /// Configured bucket capacity, when known.
        limit: Option<u64>,
        /// Tokens remaining in the bucket, when known.
        remaining: Option<u64>,
        /// Unix epoch timestamp at which the bucket will be full again, when known.
        reset_epoch: Option<u64>,
    },

    /// A secret referenced by the upstream auth config is missing from the
    /// credential store, or not accessible to the tenant, at request time.
    /// Canonical `unauthenticated` (401), reason `AUTH_CREDENTIAL_NOT_FOUND`.
    #[error("{detail}")]
    SecretNotFound {
        /// Human-readable explanation of the failure.
        detail: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
    },

    /// A management-plane `secret_ref` did not resolve to an accessible
    /// secret — not provisioned yet, or not shared with the tenant. A state
    /// precondition rather than a malformed argument: the same request
    /// succeeds once the secret becomes accessible, so in-process callers
    /// (gear provisioning loops) can distinguish it from `Validation` and
    /// retry. Maps to canonical `failed_precondition` (HTTP 400), unlike the
    /// request-time [`DomainError::SecretNotFound`] (401).
    #[error("{detail}")]
    SecretRefNotAccessible {
        /// The auth config key that holds the reference, for example
        /// `auth.config.client_secret_ref`.
        field: &'static str,
        /// Human-readable explanation of the failure.
        detail: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
    },

    /// The credential store failed or timed out while a request read its
    /// secret (an auth plugin, or `request_ref` mode, ADR-0022). Canonical
    /// `service_unavailable` (503), reason `CREDENTIAL_STORE_UNAVAILABLE`.
    #[error("{detail}")]
    CredentialStoreUnavailable {
        /// Human-readable explanation of the failure; never names the
        /// reference.
        detail: String,
        /// The credential store's own retry hint, when it gave one; the
        /// REST mapping falls back to its transient default.
        retry_after: Option<std::time::Duration>,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
    },

    /// The token endpoint of the identity provider an auth plugin fetches a
    /// token from failed: transport error, timeout, 408, 429 or 5xx.
    /// Canonical `service_unavailable` (503), reason
    /// `IDENTITY_PROVIDER_UNAVAILABLE`; the upstream was not contacted.
    #[error("{detail}")]
    IdpUnavailable {
        /// Human-readable explanation of the failure; never names a secret.
        detail: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
    },

    /// The identity provider an auth plugin fetches a token from answered
    /// with an invalid response. Canonical `service_unavailable` with a 502
    /// override; the upstream was not contacted.
    #[error("{detail}")]
    IdpInvalidResponse {
        /// Human-readable explanation of the failure; never names a secret.
        detail: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
    },

    /// The tenant resolver is unavailable: none is registered (yet), it
    /// answered `ServiceUnavailable`, it did not answer in time, or it
    /// rejected OAGW's own credential. Canonical
    /// `service_unavailable` (503) with the resolver's retry hint or the
    /// transient default; no upstream was contacted.
    #[error("{detail}")]
    TenantResolverUnavailable {
        /// Human-readable explanation of the failure (logged, not sent).
        detail: String,
        /// The resolver's own retry hint, when it gave one; the REST mapping
        /// falls back to its transient default.
        retry_after: Option<std::time::Duration>,
    },

    /// The upstream returned an invalid or failing response.
    #[error("{detail}")]
    DownstreamError {
        /// Human-readable explanation of the failure.
        detail: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
        /// Whether the request may have reached the upstream.
        dispatch: Dispatch,
    },

    /// The upstream violated the protocol (e.g. malformed HTTP).
    #[error("{detail}")]
    ProtocolError {
        /// Human-readable explanation of the failure.
        detail: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
        /// Whether the request may have reached the upstream.
        dispatch: Dispatch,
    },

    /// Connecting to the upstream timed out.
    #[error("{detail}")]
    ConnectionTimeout {
        /// Human-readable explanation of the failure.
        detail: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
        /// Whether the request may have reached the upstream.
        dispatch: Dispatch,
    },

    /// The upstream did not respond within the request timeout.
    #[error("{detail}")]
    RequestTimeout {
        /// Human-readable explanation of the failure.
        detail: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
        /// Whether the request may have reached the upstream.
        dispatch: Dispatch,
    },

    /// A guard plugin rejected the request with a specific status and error code.
    #[error("guard rejected: {detail}")]
    GuardRejected {
        /// HTTP status code chosen by the guard plugin.
        status: u16,
        /// Machine-readable error code chosen by the guard plugin.
        error_code: String,
        /// Human-readable explanation of the failure.
        detail: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
        /// Optional identifier of the resource the rejection refers to.
        /// Lets the REST mapping route 404/409 rejections to canonical
        /// `not_found` / `already_exists` instead of the
        /// `failed_precondition` / `aborted` fallback.
        resource_id: Option<String>,
    },

    /// CORS: the request origin is not in the allowed origins list.
    #[error("CORS origin not allowed: {origin}")]
    CorsOriginNotAllowed {
        /// The rejected `Origin` header value.
        origin: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
    },

    /// CORS: the request method is not in the allowed methods list.
    #[error("CORS method not allowed: {method}")]
    CorsMethodNotAllowed {
        /// The rejected request method.
        method: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
    },

    /// The upstream response stream was aborted mid-transfer.
    #[error("{detail}")]
    StreamAborted {
        /// Human-readable explanation of the failure.
        detail: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
        /// Whether the request may have reached the upstream.
        dispatch: Dispatch,
    },

    /// The upstream link is unavailable (e.g. no healthy endpoint or connection refused).
    #[error("{detail}")]
    LinkUnavailable {
        /// Human-readable explanation of the failure.
        detail: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
        /// Whether the request may have reached the upstream.
        dispatch: Dispatch,
    },

    /// The circuit breaker for the upstream is open.
    #[error("{detail}")]
    CircuitBreakerOpen {
        /// Human-readable explanation of the failure.
        detail: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
        /// How long until the breaker lets a probe through (`Retry-After`).
        retry_after: std::time::Duration,
    },

    /// The connection was idle for longer than the idle timeout.
    #[error("{detail}")]
    IdleTimeout {
        /// Human-readable explanation of the failure.
        detail: String,
        /// Request instance URI the error relates to (used as the problem `instance`).
        instance: String,
    },

    /// A referenced plugin is not registered.
    #[error("plugin not found: {gts_id}: {detail}")]
    PluginNotFound {
        /// GTS ID of the missing plugin.
        gts_id: String,
        /// Human-readable explanation of the failure.
        detail: String,
    },

    /// The plugin cannot be removed because it is still referenced.
    #[error("plugin in use: {gts_id}: {detail}")]
    PluginInUse {
        /// GTS ID of the plugin in use.
        gts_id: String,
        /// Human-readable explanation of the failure.
        detail: String,
    },

    /// The request was denied by the authorization policy.
    #[error("access forbidden [{reason}]: {detail}")]
    Forbidden {
        /// Stable, machine-readable code identifying the policy
        /// rule or subsystem that denied the request. Comes from
        /// `AccessDenial::Pdp { reason }`'s `reason.error_code`
        /// when the PDP supplies one, or from a fixed taxonomy
        /// (`AUTHZ_DENIED`, `TENANT_RESOLVER_UNAUTHORIZED`, …)
        /// otherwise. Surfaces on the wire as the
        /// `permission_denied.reason` field — clients branch on
        /// this, not on `detail`.
        reason: String,
        /// Human-readable explanation of the failure.
        detail: String,
        /// The resource the denial is reported on; selects the wire
        /// `resource_type`.
        entity: DeniedOn,
    },
}

impl DomainError {
    /// Construct a [`DomainError::NotFound`] for the given entity kind and ID.
    #[must_use]
    pub fn not_found(entity: &'static str, id: Uuid) -> Self {
        Self::NotFound { entity, id }
    }

    /// Construct a [`DomainError::RegistryManaged`] for the given entity kind and ID.
    #[must_use]
    pub fn registry_managed(entity: &'static str, id: Uuid) -> Self {
        Self::RegistryManaged { entity, id }
    }

    /// Construct a [`DomainError::Conflict`] for the given entity kind, resource and detail.
    #[must_use]
    pub fn conflict(
        entity: &'static str,
        resource: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self::Conflict {
            entity,
            resource: resource.into(),
            detail: detail.into(),
        }
    }

    /// Construct a generic validation error without a specific field.
    /// Sites that know which input was bad should use [`Self::validation_for`]
    /// instead so the wire response can pin the offending field.
    #[must_use]
    pub fn validation(detail: impl Into<String>) -> Self {
        Self::Validation {
            field: "",
            reason: field::VALIDATION,
            detail: detail.into(),
            instance: String::new(),
        }
    }

    /// Construct a validation error scoped to a specific field with a
    /// stable reason code. The field name lands in
    /// `context.field_violations[].field` on the wire, and the reason in
    /// `context.field_violations[].reason`.
    #[must_use]
    pub fn validation_for(
        field: &'static str,
        reason: &'static str,
        detail: impl Into<String>,
    ) -> Self {
        Self::Validation {
            field,
            reason,
            detail: detail.into(),
            instance: String::new(),
        }
    }

    /// Construct a [`DomainError::UpstreamDisabled`] for the given upstream alias.
    #[must_use]
    pub fn upstream_disabled(alias: impl Into<String>) -> Self {
        Self::UpstreamDisabled {
            alias: alias.into(),
        }
    }

    /// Construct a [`DomainError::Internal`] with the given message.
    #[must_use]
    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal {
            message: message.into(),
        }
    }

    /// Construct a [`DomainError::Forbidden`] with the given detail message
    /// and the default `AUTHZ_DENIED` reason. Sites that have a more
    /// specific stable code should call [`Self::forbidden_with_reason`].
    #[must_use]
    pub fn forbidden(detail: impl Into<String>) -> Self {
        Self::Forbidden {
            reason: reason::permission::AUTHZ_DENIED.into(),
            detail: detail.into(),
            entity: DeniedOn::Proxy,
        }
    }

    /// Construct a [`DomainError::Forbidden`] with an explicit machine-readable
    /// reason code. The reason flows to `permission_denied.reason` on the wire.
    #[must_use]
    pub fn forbidden_with_reason(reason: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::Forbidden {
            reason: reason.into(),
            detail: detail.into(),
            entity: DeniedOn::Proxy,
        }
    }

    /// Report a [`DomainError::Forbidden`] on `entity` instead of the proxy.
    /// Other variants are returned unchanged.
    #[must_use]
    pub fn on_entity(self, entity: DeniedOn) -> Self {
        match self {
            Self::Forbidden {
                reason,
                detail,
                entity: _,
            } => Self::Forbidden {
                reason,
                detail,
                entity,
            },
            other => other,
        }
    }
}

// ---------------------------------------------------------------------------
// From<RepositoryError>
// ---------------------------------------------------------------------------

impl From<RepositoryError> for DomainError {
    fn from(e: RepositoryError) -> Self {
        match e {
            RepositoryError::NotFound { entity, id } => Self::NotFound { entity, id },
            RepositoryError::RevisionMismatch { entity, id } => {
                Self::RevisionMismatch { entity, id }
            }
            RepositoryError::Conflict {
                entity,
                resource,
                detail,
            } => Self::Conflict {
                entity,
                resource,
                detail,
            },
            RepositoryError::RouteOverlap(overlap) => Self::Conflict {
                entity: "route",
                resource: overlap.id.to_string(),
                detail: format!(
                    "route overlap: an enabled route ('{}') already serves method {:?} \
                     with the same path and priority",
                    overlap.id, overlap.method
                ),
            },
            // Callers that know the request path map this one themselves.
            RepositoryError::SeparatorBypass => {
                crate::domain::route_matching::SeparatorBypass.into_error("")
            }
            RepositoryError::Internal(message) => Self::Internal { message },
        }
    }
}

// ---------------------------------------------------------------------------
// Tenant-resolver errors
// ---------------------------------------------------------------------------

impl DomainError {
    /// Only a tenant `NotFound` ([`tenant_resolver_sdk::is_tenant_not_found`]) signals
    /// absence. Map outages and timeouts to [`Self::TenantResolverUnavailable`] (503,
    /// retry hint preserved) so registry reconciliation retries. The reads carry OAGW's
    /// own credential, so a rejected one is an outage too, never a refusal of the caller.
    /// Other failures become `Internal`.
    pub(crate) fn from_tenant_resolver(e: toolkit_canonical_errors::CanonicalError) -> Self {
        use toolkit_canonical_errors::CanonicalError;

        if let Some(tenant_id) = tenant_resolver_sdk::error::not_found_tenant_id(&e) {
            tracing::warn!(tenant_id = %tenant_id, "tenant not found during hierarchy resolution");
            return Self::NotFound {
                entity: "tenant",
                id: tenant_id.0,
            };
        }
        match e {
            CanonicalError::PermissionDenied { .. } => Self::Forbidden {
                reason: reason::permission::TENANT_RESOLVER_UNAUTHORIZED.into(),
                detail: "tenant resolver: unauthorized".to_string(),
                entity: DeniedOn::Proxy,
            },
            CanonicalError::Unauthenticated { .. } => Self::TenantResolverUnavailable {
                retry_after: None,
                detail: "tenant resolver rejected OAGW's own credential".to_owned(),
            },
            CanonicalError::ServiceUnavailable { .. } | CanonicalError::DeadlineExceeded { .. } => {
                Self::TenantResolverUnavailable {
                    retry_after: e.retry_after_seconds().map(std::time::Duration::from_secs),
                    detail: format!("tenant resolver unavailable: {e}"),
                }
            }
            other => Self::Internal {
                message: format!("tenant resolver internal error: {other}"),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// From<EnforcerError>
// ---------------------------------------------------------------------------

/// Convert an authorization enforcer error into a domain error.
impl From<authz_resolver_sdk::EnforcerError> for DomainError {
    fn from(e: authz_resolver_sdk::EnforcerError) -> Self {
        use authz_resolver_sdk::{AccessDenial, EnforcerError};

        // A denial is the policy working, logged where it is decided; only
        // a failure to evaluate is an error.
        if !matches!(e, EnforcerError::AccessDenied(_)) {
            tracing::error!(error = %e, "OAGW authorization check failed");
        }
        match e {
            EnforcerError::AccessDenied(AccessDenial::Pdp { reason }) => match reason {
                Some(r) => Self::Forbidden {
                    reason: r.error_code,
                    detail: r
                        .details
                        .unwrap_or_else(|| "access denied by policy".into()),
                    entity: DeniedOn::Proxy,
                },
                None => Self::Forbidden {
                    reason: reason::permission::AUTHZ_DENIED.into(),
                    detail: "access denied by policy".into(),
                    entity: DeniedOn::Proxy,
                },
            },
            // PEP-local access denial after successful compilation.
            EnforcerError::AccessDenied(local) => Self::Forbidden {
                reason: reason::permission::AUTHZ_DENIED.into(),
                detail: local.to_string(),
                entity: DeniedOn::Proxy,
            },
            EnforcerError::CompileFailed(_) => Self::Internal {
                message: "authorization constraint compilation failed".to_string(),
            },
            EnforcerError::EvaluationFailed(_) => Self::Internal {
                message: "authorization evaluation failed".to_string(),
            },
            // An unknown outcome class is an internal failure, never a denial;
            // the cause is logged above.
            _ => Self::Internal {
                message: "authorization failed with an unknown outcome".to_string(),
            },
        }
    }
}
