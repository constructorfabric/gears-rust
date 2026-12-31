// Created: 2026-04-16 by Constructor Tech
// @cpt-dod:cpt-cf-resource-group-algo-sdk-foundation-map-domain-error:p1
// @cpt-dod:cpt-cf-resource-group-dod-testing-error-conversions:p2
//! Domain error types for the resource-group gear.

use authz_resolver_sdk::pep::{AccessDenial, ConstraintCompileError, EnforcerError};
use thiserror::Error;
use toolkit_db::{HasRetrySource, RetrySource};

/// Domain-specific errors for the resource-group gear.
#[allow(unknown_lints, de0309_must_have_domain_model)]
#[derive(Error, Debug)]
pub enum DomainError {
    #[error("Type not found: {code}")]
    TypeNotFound { code: String },

    #[error("Validation failed: {message}")]
    Validation { message: String },

    #[error("Active references exist: {message}")]
    ConflictActiveReferences { message: String },

    #[error("Group not found: {id}")]
    GroupNotFound { id: uuid::Uuid },

    #[error("Tenant not found: {tenant_id}")]
    TenantNotFound { tenant_id: uuid::Uuid },

    #[error("Group already exists: {id}")]
    GroupAlreadyExists { id: uuid::Uuid },

    #[error("Membership not found: {key}")]
    MembershipNotFound { key: String },

    #[error("Duplicate membership: {message}")]
    DuplicateMembership { key: String, message: String },

    #[error("Invalid parent type: {message}")]
    InvalidParentType { message: String },

    #[error("Cycle detected: {message}")]
    CycleDetected { message: String },

    #[error("Limit violation: {message}")]
    LimitViolation { message: String },

    #[error("Conflict: {message}")]
    Conflict { message: String },

    /// Second tenant-type root rejected.
    ///
    /// Raised when a `create_group`/`update_group` would leave the RG forest
    /// with more than one root group whose GTS type code starts with a
    /// configured tenant-type prefix (default `TENANT_GROUP_TYPE_ID`). Enforces
    /// `cpt-cf-resource-group-fr-enforce-tenant-root-uniqueness`. Maps to
    /// canonical `already_exists` (HTTP 409) with `existing_root_id` as the
    /// `resource_name`.
    #[error("Tenant root already exists (id={existing_root_id}): {detail}")]
    TenantRootAlreadyExists {
        existing_root_id: uuid::Uuid,
        detail: String,
    },

    /// Cross-tenant link rejected when adding a membership.
    ///
    /// Raised by `MembershipService::add_membership` when the target group's
    /// tenant differs from the tenant of any existing membership for the same
    /// `(resource_type, resource_id)` pair. A resource must belong to groups
    /// of a single tenant.
    #[error("Tenant incompatibility: {message}")]
    TenantIncompatibility { message: String },

    /// A membership guard registered by another gear refused the change.
    /// `reason` is the guard's stable machine code and reaches the client as
    /// the 403 problem's reason; `detail` is for logs only and is never sent.
    #[error("Membership refused by guard ({reason}): {detail}")]
    MembershipRefused { reason: String, detail: String },

    #[error("Access denied: {message}")]
    AccessDenied { message: String },

    /// The types registry refused the caller's credential (401/403); kept
    /// unchanged so the caller sees the registry's own refusal.
    #[error("Types registry refused the caller: {0}")]
    RegistryRefusedCaller(toolkit_canonical_errors::CanonicalError),

    /// A dependency read failed transiently; `retry_after_seconds` carries
    /// the dependency's own retry hint, when it gave one.
    #[error("Service unavailable: {message}")]
    ServiceUnavailable {
        message: String,
        retry_after_seconds: Option<u64>,
    },

    #[error("Database error: {0}")]
    Database(sea_orm::DbErr),

    #[error("Internal error")]
    InternalError,
}

/// The driver error a retried transaction classifies: `PostgreSQL`
/// serialization failures and deadlocks, `MySQL`/`InnoDB` deadlocks, `SQLite`
/// `BUSY`/`BUSY_SNAPSHOT`.
impl HasRetrySource for DomainError {
    fn retry_source(&self) -> Option<RetrySource<'_>> {
        self.db_err().map(Into::into)
    }
}

impl DomainError {
    /// Returns the underlying `DbErr` if this is a database failure.
    ///
    /// Also the retry source of the domain's retried transactions (see the
    /// [`HasRetrySource`] impl).
    #[must_use]
    pub fn db_err(&self) -> Option<&sea_orm::DbErr> {
        match self {
            DomainError::Database(err) => Some(err),
            _ => None,
        }
    }

    /// Returns `true` when this error wraps a `PostgreSQL` serialization
    /// failure — SQLSTATE `40001` or the canonical "could not serialize access"
    /// message — caused by concurrent writers under SERIALIZABLE isolation.
    ///
    /// Detection is text-based on the wrapped `DbErr`, so it picks up both the
    /// SQLSTATE code and the human-readable form regardless of which backend
    /// driver formatted the error.
    #[must_use]
    pub fn is_serialization_failure(&self) -> bool {
        let Some(err) = self.db_err() else {
            return false;
        };
        let s = err.to_string();
        s.contains("40001") || s.contains("could not serialize access")
    }

    pub fn type_not_found(code: impl Into<String>) -> Self {
        Self::TypeNotFound { code: code.into() }
    }

    pub fn validation(message: impl Into<String>) -> Self {
        Self::Validation {
            message: message.into(),
        }
    }

    pub fn conflict_active_references(message: impl Into<String>) -> Self {
        Self::ConflictActiveReferences {
            message: message.into(),
        }
    }

    #[must_use]
    pub fn group_not_found(id: uuid::Uuid) -> Self {
        Self::GroupNotFound { id }
    }

    #[must_use]
    pub fn group_already_exists(id: uuid::Uuid) -> Self {
        Self::GroupAlreadyExists { id }
    }

    #[must_use]
    pub fn tenant_not_found(tenant_id: uuid::Uuid) -> Self {
        Self::TenantNotFound { tenant_id }
    }

    pub fn membership_not_found(key: impl Into<String>) -> Self {
        Self::MembershipNotFound { key: key.into() }
    }

    pub fn duplicate_membership(key: impl Into<String>, message: impl Into<String>) -> Self {
        Self::DuplicateMembership {
            key: key.into(),
            message: message.into(),
        }
    }

    pub fn invalid_parent_type(message: impl Into<String>) -> Self {
        Self::InvalidParentType {
            message: message.into(),
        }
    }

    pub fn cycle_detected(message: impl Into<String>) -> Self {
        Self::CycleDetected {
            message: message.into(),
        }
    }

    pub fn limit_violation(message: impl Into<String>) -> Self {
        Self::LimitViolation {
            message: message.into(),
        }
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict {
            message: message.into(),
        }
    }

    pub fn tenant_root_already_exists(
        existing_root_id: uuid::Uuid,
        detail: impl Into<String>,
    ) -> Self {
        Self::TenantRootAlreadyExists {
            existing_root_id,
            detail: detail.into(),
        }
    }

    pub fn membership_refused(reason: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::MembershipRefused {
            reason: reason.into(),
            detail: detail.into(),
        }
    }

    pub fn tenant_incompatibility(message: impl Into<String>) -> Self {
        Self::TenantIncompatibility {
            message: message.into(),
        }
    }

    /// Wrap an arbitrary message as a `DomainError::Database`.
    ///
    /// Used by infra code that produces non-`DbErr` failures (e.g., a row that
    /// the schema guarantees exists is unexpectedly missing). The message is
    /// stored inside `DbErr::Custom`, preserving the typed-`DbErr` invariant
    /// expected by [`Self::db_err`].
    pub fn database(message: impl Into<String>) -> Self {
        Self::Database(sea_orm::DbErr::Custom(message.into()))
    }
}

// The SDK-facing `From<DomainError> for ResourceGroupError` ladder was
// removed per ADR 0005: the SDK trait boundary is now `CanonicalError`,
// and `ResourceGroupError` is an opt-in `From<CanonicalError>` projection
// in the SDK crate. The single authoritative AIP-193 classification is
// the `From<DomainError> for CanonicalError` ladder in
// `crate::api::rest::error`.

impl From<sea_orm::DbErr> for DomainError {
    fn from(e: sea_orm::DbErr) -> Self {
        DomainError::Database(e)
    }
}

// TODO(DE1302): the non-`Sea` arm collapses `toolkit_db::DbError` into a
// `Custom(String)` via `.to_string()`, dropping the source chain. Refactor
// `DomainError::Database` (or add a `Box<dyn Error + Send + Sync>` variant)
// so non-Sea variants can be wrapped without stringification, then remove
// this allow.
#[allow(unknown_lints, de1302_error_from_to_string)]
impl From<toolkit_db::DbError> for DomainError {
    fn from(e: toolkit_db::DbError) -> Self {
        // Preserve the typed `DbErr` when present (so retry detection via
        // `db_err()` stays accurate); otherwise fall back to a `Custom` wrap.
        match e {
            toolkit_db::DbError::Sea(db_err) => DomainError::Database(db_err),
            other => DomainError::database(other.to_string()),
        }
    }
}

impl From<EnforcerError> for DomainError {
    fn from(e: EnforcerError) -> Self {
        match e {
            EnforcerError::AccessDenied(AccessDenial::Pdp { reason }) => {
                DomainError::AccessDenied {
                    message: reason.map_or_else(
                        || "access denied by PDP".to_owned(),
                        |reason| format!("access denied by PDP: {reason:?}"),
                    ),
                }
            }
            // PEP-local refusal; it carries no PDP reason.
            EnforcerError::AccessDenied(local) => DomainError::AccessDenied {
                message: local.to_string(),
            },
            // A PDP that emits a native predicate whose capability this gear
            // never advertised (e.g. `in_tenant_subtree` — RG has no
            // `tenant_closure` projection) violates the capability
            // negotiation contract. The PEP fails compilation closed; surface
            // it as a denial rather than a 500 so callers keep a clean,
            // non-probeable error shape.
            EnforcerError::CompileFailed(ConstraintCompileError::UnadvertisedCapabilities {
                predicate,
                missing,
            }) => DomainError::AccessDenied {
                message: format!(
                    "access denied: PDP returned {predicate} predicate requiring \
                     unadvertised capabilities ({})",
                    missing.join(", ")
                ),
            },
            // PDP RPC or other constraint compilation failures are
            // infrastructure problems, not authorization denials — surface as
            // internal errors.
            EnforcerError::EvaluationFailed(_) | EnforcerError::CompileFailed(_) => {
                DomainError::InternalError
            }
            // An unknown outcome class is an internal failure, never a denial.
            unknown => {
                tracing::error!(error = %unknown, "authz failed with an unknown outcome");
                DomainError::InternalError
            }
        }
    }
}

/// Classify an `OData` pagination/filter failure (`toolkit_odata::Error`,
/// surfaced by `paginate_odata`) as caller-caused (-> `Validation`, HTTP
/// 400) or a genuine backend failure (-> `Database`, HTTP 500).
///
/// Mirrors the split `toolkit_odata::problem_mapping`'s
/// `From<Error> for CanonicalError` already applies to the `OData`-native
/// error surface: every variant except `Db`/`ParsingUnavailable` originates
/// from a client-supplied `$filter` / `$orderby` / cursor and is never a
/// backend fault, so it must map to `Validation`, not `Database`.
///
/// Used by every list repository of this gear — `list_memberships`
/// , `list_groups` and `list_types` (ML-7391) — so a malformed
/// `$filter` (unknown field, type mismatch, bad `$orderby` field, stale
/// cursor) surfaces as 400 instead of being folded into a blanket 500
/// alongside actual DB failures.
// TODO(DE1302): both arms collapse the typed `toolkit_odata::Error` into a
// `String` via `.to_string()`, dropping the source chain. `DomainError` has
// no variant able to carry a source for this case. Removing this allow needs
// either such a variant or the toolkit-side classification API that hands
// back the typed error (see ML-6207), after which the arms can wrap instead
// of stringify.
#[allow(unknown_lints, de1302_error_from_to_string)]
impl From<toolkit_odata::Error> for DomainError {
    fn from(e: toolkit_odata::Error) -> Self {
        use toolkit_odata::Error as OE;
        // Both arms are spelled out on purpose: no wildcard. A variant added
        // to `toolkit_odata::Error` must break this build and force an
        // explicit 400/500 decision, rather than default into `Validation`
        // and quietly report an infrastructure failure as the caller's fault.
        match &e {
            OE::Db(_) | OE::ParsingUnavailable(_) => DomainError::database(e.to_string()),
            OE::InvalidFilter(_)
            | OE::InvalidOrderByField(_)
            | OE::OrderMismatch
            | OE::FilterMismatch
            | OE::InvalidCursor
            | OE::InvalidLimit
            | OE::OrderWithCursor
            | OE::CursorInvalidBase64
            | OE::CursorInvalidJson
            | OE::CursorInvalidVersion
            | OE::CursorInvalidKeys
            | OE::CursorInvalidFields
            | OE::CursorInvalidDirection => DomainError::validation(e.to_string()),
        }
    }
}

#[cfg(test)]
#[path = "error_tests.rs"]
mod tests;
