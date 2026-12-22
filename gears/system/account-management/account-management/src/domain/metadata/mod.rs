//! Tenant-metadata domain gear.
//!
//! Implements FEATURE `tenant-metadata` (see
//! `gears/system/account-management/docs/features/feature-tenant-metadata.md`).
//! Owns [`MetadataService`](service::MetadataService), the
//! [`MetadataRepo`](repo::MetadataRepo) storage seam, the GTS schema
//! [`registry`] port, and the [`MetadataRow`] / [`UpsertOutcome`] value
//! types projected by the repo.

use account_management_sdk::MetadataEntry;
use gts::GtsTypeId;
use serde_json::Value;
use time::OffsetDateTime;
use uuid::Uuid;

use toolkit_macros::domain_model;

pub mod registry;
pub mod repo;
pub mod service;
pub mod type_id;

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;

/// One direct-on-tenant metadata entry.
///
/// Mirrors [`crate::infra::storage::entity::tenant_metadata::Model`]
/// column-for-column. The `value` column carries an opaque
/// GTS-validated payload; the storage entity types it as `Json` while
/// this domain model uses [`serde_json::Value`] so the service layer
/// can pass payloads from `account-management-sdk::metadata` without
/// dragging the `SeaORM` `Json` newtype into the public surface.
#[domain_model]
#[derive(Debug, Clone)]
pub struct MetadataRow {
    pub tenant_id: Uuid,
    pub schema_uuid: Uuid,
    pub value: Value,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    /// Monotonic version for the optimistic-lock contract: starts at
    /// 1, +1 per UPDATE. Pinned in
    /// [`UpsertMetadataRequest::expected_version`].
    pub version: i64,
}

/// Discriminated upsert result returned by
/// [`repo::MetadataRepo::upsert_for_tenant`].
///
/// The service layer maps the discriminator onto HTTP 201 vs 200 per
/// FEATURE §3.3 / §6 AC line 393. Both arms carry the post-upsert row
/// snapshot so the handler can build the response body without a
/// follow-up `SELECT`.
#[domain_model]
#[derive(Debug, Clone)]
pub enum UpsertOutcome {
    /// The row did not exist before this call — maps to HTTP 201.
    Inserted(MetadataRow),
    /// The row already existed and was updated — maps to HTTP 200.
    Updated(MetadataRow),
}

impl UpsertOutcome {
    /// Borrow the post-upsert row snapshot regardless of arm.
    #[must_use]
    pub fn row(&self) -> &MetadataRow {
        match self {
            Self::Inserted(row) | Self::Updated(row) => row,
        }
    }

    /// Convert into the post-upsert row, dropping the insert/update
    /// discriminator. Useful for unit tests that only need to assert on
    /// the column shape.
    #[must_use]
    pub fn into_row(self) -> MetadataRow {
        match self {
            Self::Inserted(row) | Self::Updated(row) => row,
        }
    }

    /// Returns `true` iff the upsert created a new row.
    #[must_use]
    pub const fn was_inserted(&self) -> bool {
        matches!(self, Self::Inserted(_))
    }
}

/// A metadata entry as [`MetadataService`](service::MetadataService) reads
/// and writes it: the contract's [`MetadataEntry`] plus the row version.
///
/// The version backs the optimistic lock of [`UpsertMetadataRequest`]. It is
/// not part of the SDK contract because the REST routes carry neither the
/// version nor an expected-version precondition; the local client and the
/// REST handlers drop it when they project to [`MetadataEntry`].
#[derive(Debug, Clone, PartialEq)]
pub struct MetadataRecord {
    /// Chained `gts.cf.core.am.tenant_metadata.v1~...` identifier.
    pub type_id: GtsTypeId,
    /// Opaque GTS-validated payload.
    pub value: Value,
    /// Last-mutation timestamp.
    pub updated_at: OffsetDateTime,
    /// Row version: `1` for a new row, `+1` per update.
    pub version: i64,
}

impl MetadataRecord {
    #[must_use]
    pub const fn new(
        type_id: GtsTypeId,
        value: Value,
        updated_at: OffsetDateTime,
        version: i64,
    ) -> Self {
        Self {
            type_id,
            value,
            updated_at,
            version,
        }
    }
}

impl From<MetadataRecord> for MetadataEntry {
    fn from(record: MetadataRecord) -> Self {
        Self::new(record.type_id, record.value, record.updated_at)
    }
}

/// Input of [`MetadataService::upsert_metadata`](service::MetadataService::upsert_metadata).
///
/// The contract's upsert carries `(type_id, value)` only; the optional
/// version precondition is reachable in process through the service, not
/// through the SDK contract or REST.
#[derive(Debug, Clone, PartialEq)]
pub struct UpsertMetadataRequest {
    /// Chained `gts.cf.core.am.tenant_metadata.v1~...` identifier.
    pub type_id: GtsTypeId,
    /// Payload to upsert; must be non-null and match the registered schema.
    pub value: Value,
    /// Optimistic-lock precondition. `None` is last-write-wins; `Some(v)`
    /// requires the stored row's version to equal `v` (`Some(0)`: only
    /// create) and fails with `MetadataVersionMismatch` otherwise.
    pub expected_version: Option<i64>,
}

impl UpsertMetadataRequest {
    /// A request without a version precondition.
    #[must_use]
    pub const fn new(type_id: GtsTypeId, value: Value) -> Self {
        Self {
            type_id,
            value,
            expected_version: None,
        }
    }

    /// Attach an optimistic-lock precondition.
    #[must_use]
    pub const fn with_expected_version(mut self, v: i64) -> Self {
        self.expected_version = Some(v);
        self
    }
}
