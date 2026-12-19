//! Tenant Metadata SDK contract — wire-shape types only.
//!
//! The SDK ships the JSON-serialisable shapes that cross the
//! [`crate::AccountManagementApi`] contract boundary; validation of
//! the chained `type_id` string (root-segment check, schema-shape
//! check, GTS-syntax validation) lives **inside** the AM impl crate
//! and surfaces as [`AccountManagementError::InvalidArgument`](crate::AccountManagementError::InvalidArgument) at the boundary.
//! The SDK does not expose a wrapper newtype, the deterministic
//! `UUIDv5` derivation, or the per-schema validation error vocabulary —
//! those are AM internal concerns hidden behind the trait surface.
//!
//! Exposed shapes:
//!
//! * [`MetadataEntry`] — per-tenant metadata projection returned by
//!   reads. `value` is the opaque GTS-validated payload, kept as
//!   [`serde_json::Value`] so downstream consumers do not need a typed
//!   schema dependency. `updated_at` is wire-serialised as RFC 3339.
//! * [`ResolvedMetadata`] — result of the inheritance-aware
//!   [`crate::AccountManagementApi::resolve_metadata`] walk.
//! * [`MetadataEntryQuery`] / [`MetadataEntryFilterField`] — `OData`
//!   filter / orderby column declaration used by both the AM repo
//!   layer (`paginate_odata`) and type-safe SDK consumers building
//!   `$filter` predicates.
//!
//! These are also the REST wire shapes of the metadata routes, so the
//! generated REST client reads the route bodies into them unchanged. The
//! upsert payload is the bare JSON value (the route's body), so it has no
//! request type of its own. The row version AM keeps for optimistic
//! locking is not part of this contract: the REST routes carry neither the
//! version nor an expected-version precondition.
//!
//! # Why `GtsTypeId` on the SDK boundary (no AM-local newtype)
//!
//! `type_id` is typed as the upstream [`gts::GtsTypeId`] —
//! platform-standard marker for "this string is a GTS schema id" used
//! by sibling SDKs that traffic in chained schema identifiers (e.g.
//! `account_management_sdk::idp::TenantContext::tenant_type`,
//! `account_management_sdk::idp_user::UserTenantContext::tenant_type`,
//! `account_management_sdk::tenant::CreateTenantInput::tenant_type`).
//! Serde sees it as a plain string (the upstream impls forward to
//! `String`-shaped serialize / deserialize), so the wire shape is a
//! plain string and the Rust API gains a type-level discriminator
//! over arbitrary strings. All validation + UUID derivation runs
//! inside AM impl (see
//! `crate::domain::metadata::type_id::ParsedTypeId`), keeping the
//! SDK free of AM-specific types.

use gts::GtsTypeId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use time::serde::rfc3339;
use toolkit_odata_macros::ODataFilterable;
use uuid::Uuid;

/// Public projection of one direct-on-tenant metadata entry.
///
/// Returned by the GET / list endpoints. `type_id` is the chained
/// `gts.cf.core.am.tenant_metadata.v1~vendor.app.foo.v1~` identifier
/// (always valid because AM impl hydrated it via the types-registry
/// reverse lookup); `value` is the GTS-validated JSON payload;
/// `updated_at` is wire-serialised as RFC 3339.
///
/// `created_at` is intentionally omitted from the public projection:
/// FEATURE §3.1 / §6 only surfaces `updated_at` for cache-validation;
/// keeping the projection minimal avoids leaking row-history details
/// the public contract has not committed to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct MetadataEntry {
    /// Chained `gts.cf.core.am.tenant_metadata.v1~vendor.app.foo.v1~`
    /// identifier. Always a valid AM tenant-metadata schema id on the
    /// reads path (server hydrated from the types-registry). Typed
    /// via [`GtsTypeId`] so the Rust API discriminates it from
    /// arbitrary strings; the JSON wire shape stays a plain string
    /// (upstream serde impls).
    pub type_id: GtsTypeId,
    /// Opaque GTS-validated payload.
    pub value: Value,
    /// Last-mutation timestamp.
    #[serde(with = "rfc3339")]
    pub updated_at: OffsetDateTime,
}

impl MetadataEntry {
    /// Build a new [`MetadataEntry`]. The `#[non_exhaustive]` marker
    /// requires consumers to use this constructor (or struct-update
    /// syntax) so future field additions stay SemVer-safe.
    #[must_use]
    pub const fn new(type_id: GtsTypeId, value: Value, updated_at: OffsetDateTime) -> Self {
        Self {
            type_id,
            value,
            updated_at,
        }
    }
}

/// Effective metadata of a tenant for one schema, as resolved by
/// [`crate::AccountManagementApi::resolve_metadata`].
///
/// `resolved == false` (and no `value`) is the legitimate "no value
/// anywhere in the chain" outcome: an `OverrideOnly` schema with no direct
/// row, a `self_managed` barrier, or a walk that reached the root without a
/// hit. It is distinct from the `NotFound` that
/// [`crate::AccountManagementApi::get_metadata`] raises for a missing
/// direct row. The serialized form is the body of
/// `GET /account-management/v1/tenants/{tenant_id}/metadata/{type_id}/resolved`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ResolvedMetadata {
    /// The tenant the walk started from (echoed from the request).
    pub tenant_id: Uuid,
    /// The requested chained schema id (echoed from the request).
    pub type_id: GtsTypeId,
    /// Whether a value was found on the tenant or an ancestor.
    pub resolved: bool,
    /// The effective payload; present exactly when `resolved` is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
}

impl ResolvedMetadata {
    /// Build a resolution result; `resolved` follows from `value`.
    #[must_use]
    pub fn new(tenant_id: Uuid, type_id: GtsTypeId, value: Option<Value>) -> Self {
        Self {
            tenant_id,
            type_id,
            resolved: value.is_some(),
            value,
        }
    }
}

/// Drives [`ODataFilterable`] derive. Never constructed (struct +
/// `dead_code` allow). Exposes `updated_at` + `schema_uuid`; chained
/// `type_id` is not filterable — exact lookups go through
/// [`crate::AccountManagementApi::get_metadata`].
#[derive(ODataFilterable)]
#[allow(dead_code)]
pub struct MetadataEntryQuery {
    /// Last-mutation timestamp — exposed for cursor pagination and
    /// "recent changes" predicates.
    #[odata(filter(kind = "DateTimeUtc"))]
    pub updated_at: OffsetDateTime,
    /// Deterministic `UUIDv5` derived server-side from the chained
    /// `type_id` (via the upstream `gts::GtsId::to_uuid()` namespace).
    /// Exposed as a filter / order field so the repo layer can
    /// stable-sort rows whose `updated_at` collide. Callers can also
    /// use it for an exact `$filter=schema_uuid eq <uuid>` lookup
    /// when they already have the derived id in hand; the public
    /// `get_metadata` / `resolve_metadata` paths consume the chained
    /// `type_id` directly so most consumers will not touch this
    /// field on the filter surface.
    #[odata(filter(kind = "Uuid"))]
    pub schema_uuid: Uuid,
}

pub use MetadataEntryQueryFilterField as MetadataEntryFilterField;

#[cfg(test)]
#[path = "metadata_tests.rs"]
mod tests;
