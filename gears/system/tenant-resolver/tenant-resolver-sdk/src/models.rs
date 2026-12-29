//! Models of the tenant resolver contracts.
//!
//! Every struct and enum except [`TenantId`] is `#[non_exhaustive]`: build it
//! with its constructor and `with_*` builders, so fields can be added without
//! a breaking change. [`TenantId`] is a fixed newtype over a UUID: its shape
//! does not change. Options sent as a query string keep their scalar fields
//! optional on the wire; the accessors apply the defaults.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use toolkit_canonical_errors::CanonicalError;
use uuid::Uuid;

use crate::error::invalid_argument;
use crate::paging::{DEFAULT_DESCENDANTS_LIMIT, DescendantsCursor};

/// The most ids one [`GetTenantsRequest`] may carry.
pub const MAX_GET_TENANTS_IDS: usize = 1000;

/// Bytes of the largest valid [`GetTenantsRequest`] in its canonical JSON form:
/// [`MAX_GET_TENANTS_IDS`] ids and every status once. A REST body limit below
/// this refuses valid requests; whitespace beyond it is the caller's cost.
pub const MAX_GET_TENANTS_BODY_BYTES: usize = 39_051;

/// Unique identifier of a tenant. On the wire a plain UUID string.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(transparent)]
#[schema(value_type = String, format = Uuid)]
pub struct TenantId(pub Uuid);

impl TenantId {
    /// Returns the nil UUID wrapped as a `TenantId`.
    #[must_use]
    pub fn nil() -> Self {
        Self(Uuid::nil())
    }

    /// Returns `true` if the inner UUID is the nil UUID.
    #[must_use]
    pub fn is_nil(&self) -> bool {
        self.0.is_nil()
    }
}

impl fmt::Display for TenantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl From<Uuid> for TenantId {
    fn from(id: Uuid) -> Self {
        Self(id)
    }
}

impl FromStr for TenantId {
    type Err = uuid::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Uuid::from_str(s).map(Self)
    }
}

/// Tenant lifecycle status.
///
/// Strict on the wire: an unknown value is a decode error, so a caller fails
/// closed instead of treating a status it does not know as one it does. Adding
/// a status is a coordinated rollout.
///
/// Mirrors the SMALLINT encoding stored in `tenants.status` and
/// `tenant_closure.descendant_status` (`Active = 1`, `Suspended = 2`,
/// `Deleted = 3`). Use [`as_smallint`] / [`from_smallint`] to cross the DB
/// boundary so the mapping stays in one place.
///
/// [`as_smallint`]: TenantStatus::as_smallint
/// [`from_smallint`]: TenantStatus::from_smallint
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TenantStatus {
    /// Tenant is active and operational.
    #[default]
    Active,
    /// Tenant is temporarily suspended.
    Suspended,
    /// Tenant has been deleted (soft delete).
    Deleted,
}

impl TenantStatus {
    /// Canonical SMALLINT encoding used by the AM-owned schema.
    ///
    /// Pinned to `Active = 1`, `Suspended = 2`, `Deleted = 3` to match
    /// the `CHECK (status IN (1, 2, 3))` constraint on `tenants.status`
    /// and the equivalent `descendant_status` constraint on
    /// `tenant_closure`. `0` is reserved for AM-internal `Provisioning`,
    /// which is not part of the SDK contract.
    #[must_use]
    pub const fn as_smallint(self) -> i16 {
        match self {
            Self::Active => 1,
            Self::Suspended => 2,
            Self::Deleted => 3,
        }
    }

    /// Parse from the SMALLINT encoding. Returns `None` for any value
    /// outside the SDK-visible domain `{1, 2, 3}` (in particular the
    /// AM-internal `0 = provisioning` code is rejected, since
    /// `Provisioning` is not part of [`TenantStatus`]).
    #[must_use]
    pub const fn from_smallint(value: i16) -> Option<Self> {
        match value {
            1 => Some(Self::Active),
            2 => Some(Self::Suspended),
            3 => Some(Self::Deleted),
            _ => None,
        }
    }

    /// Every status, in SMALLINT order. A slice, so that a new status does not
    /// change the type.
    pub const ALL: &'static [Self] = &[Self::Active, Self::Suspended, Self::Deleted];
}

impl toolkit_contract::query::QueryScalar for TenantStatus {}

/// Controls how barriers (self-managed tenants) are handled during hierarchy traversal.
///
/// A barrier is a tenant with `self_managed = true`. By default, traversal stops
/// at barrier boundaries: a parent tenant cannot see into a self-managed subtree.
/// On the wire `respect` / `ignore`.
///
/// ```
/// use tenant_resolver_sdk::BarrierMode;
///
/// assert_eq!(BarrierMode::default(), BarrierMode::Respect);
/// ```
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum BarrierMode {
    /// Respect all barriers: stop traversal at barrier boundaries (default).
    #[default]
    Respect,
    /// Ignore barriers: traverse through self-managed tenants.
    Ignore,
}

impl toolkit_contract::query::QueryScalar for BarrierMode {}

/// Information about a tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[non_exhaustive]
pub struct TenantInfo {
    /// Unique tenant identifier.
    pub id: TenantId,
    /// Human-readable tenant name.
    pub name: String,
    /// Current status of the tenant.
    pub status: TenantStatus,
    /// Tenant type classification.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub tenant_type: Option<String>,
    /// Parent tenant ID. `None` for the root tenant (single-root tree: exactly one such tenant).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<TenantId>,
    /// Whether this tenant is self-managed (barrier).
    /// When `true`, parent tenants cannot traverse into this subtree
    /// unless `BarrierMode::Ignore` is used.
    #[serde(default)]
    pub self_managed: bool,
}

impl TenantInfo {
    /// A tenant without type or parent, not self-managed.
    #[must_use]
    pub fn new(id: TenantId, name: impl Into<String>, status: TenantStatus) -> Self {
        Self {
            id,
            name: name.into(),
            status,
            tenant_type: None,
            parent_id: None,
            self_managed: false,
        }
    }

    /// Sets the tenant type.
    #[must_use]
    pub fn with_tenant_type(mut self, tenant_type: impl Into<String>) -> Self {
        self.tenant_type = Some(tenant_type.into());
        self
    }

    /// Sets the parent tenant.
    #[must_use]
    pub fn with_parent_id(mut self, parent_id: TenantId) -> Self {
        self.parent_id = Some(parent_id);
        self
    }

    /// Marks the tenant self-managed (a barrier) or not.
    #[must_use]
    pub fn with_self_managed(mut self, self_managed: bool) -> Self {
        self.self_managed = self_managed;
        self
    }
}

/// Tenant reference for hierarchy operations (without name).
///
/// Used by `get_ancestors` and `get_descendants` to return tenant metadata
/// without the display name. If names are needed, use `get_tenants` with
/// the collected IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[non_exhaustive]
pub struct TenantRef {
    /// Unique tenant identifier.
    pub id: TenantId,
    /// Current status of the tenant.
    pub status: TenantStatus,
    /// Tenant type classification.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub tenant_type: Option<String>,
    /// Parent tenant ID. `None` for the root tenant (single-root tree: exactly one such tenant).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<TenantId>,
    /// Whether this tenant is self-managed (barrier).
    #[serde(default)]
    pub self_managed: bool,
}

impl TenantRef {
    /// A reference without type or parent, not self-managed.
    #[must_use]
    pub fn new(id: TenantId, status: TenantStatus) -> Self {
        Self {
            id,
            status,
            tenant_type: None,
            parent_id: None,
            self_managed: false,
        }
    }

    /// Sets the tenant type.
    #[must_use]
    pub fn with_tenant_type(mut self, tenant_type: impl Into<String>) -> Self {
        self.tenant_type = Some(tenant_type.into());
        self
    }

    /// Sets the parent tenant.
    #[must_use]
    pub fn with_parent_id(mut self, parent_id: TenantId) -> Self {
        self.parent_id = Some(parent_id);
        self
    }

    /// Marks the tenant self-managed (a barrier) or not.
    #[must_use]
    pub fn with_self_managed(mut self, self_managed: bool) -> Self {
        self.self_managed = self_managed;
        self
    }
}

impl From<TenantInfo> for TenantRef {
    fn from(info: TenantInfo) -> Self {
        Self {
            id: info.id,
            status: info.status,
            tenant_type: info.tenant_type,
            parent_id: info.parent_id,
            self_managed: info.self_managed,
        }
    }
}

impl From<&TenantInfo> for TenantRef {
    fn from(info: &TenantInfo) -> Self {
        Self {
            id: info.id,
            status: info.status,
            tenant_type: info.tenant_type.clone(),
            parent_id: info.parent_id,
            self_managed: info.self_managed,
        }
    }
}

/// Trait for types that expose a [`TenantStatus`].
///
/// Used by [`matches_status`] to filter both [`TenantInfo`] and
/// [`TenantRef`] without duplicating logic.
pub trait HasStatus {
    /// Returns the tenant's current status.
    fn status(&self) -> TenantStatus;
}

/// Returns `true` if the tenant matches the given status filter.
///
/// An empty `statuses` slice means "no constraint" (include all).
#[must_use]
pub fn matches_status<T: HasStatus>(tenant: &T, statuses: &[TenantStatus]) -> bool {
    statuses.is_empty() || statuses.contains(&tenant.status())
}

impl HasStatus for TenantInfo {
    fn status(&self) -> TenantStatus {
        self.status
    }
}

impl HasStatus for TenantRef {
    fn status(&self) -> TenantStatus {
        self.status
    }
}

/// Options of `get_tenant`. None yet: the struct exists so fields can be added.
#[derive(
    Debug,
    Clone,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
    toolkit_contract::QueryParams,
)]
#[non_exhaustive]
// Named fields, none yet: `QueryParams` needs them, and the wire form is `{}`.
#[allow(clippy::empty_structs_with_brackets)]
pub struct GetTenantOptions {}

impl GetTenantOptions {
    /// The default options.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Options of `get_root_tenant`. None yet: the struct exists so fields can be added.
#[derive(
    Debug,
    Clone,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
    toolkit_contract::QueryParams,
)]
#[non_exhaustive]
// Named fields, none yet: `QueryParams` needs them, and the wire form is `{}`.
#[allow(clippy::empty_structs_with_brackets)]
pub struct GetRootTenantOptions {}

impl GetRootTenantOptions {
    /// The default options.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Response of `get_tenant`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[non_exhaustive]
pub struct GetTenantResponse {
    /// The tenant.
    pub tenant: TenantInfo,
}

impl GetTenantResponse {
    /// Wraps the tenant.
    #[must_use]
    pub fn new(tenant: TenantInfo) -> Self {
        Self { tenant }
    }
}

/// Response of `get_root_tenant`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[non_exhaustive]
pub struct GetRootTenantResponse {
    /// The root tenant: the only tenant without a parent.
    pub tenant: TenantInfo,
}

impl GetRootTenantResponse {
    /// Wraps the root tenant.
    #[must_use]
    pub fn new(tenant: TenantInfo) -> Self {
        Self { tenant }
    }
}

/// Request of `get_tenants`: up to [`MAX_GET_TENANTS_IDS`] ids and an optional
/// status filter.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[non_exhaustive]
pub struct GetTenantsRequest {
    /// The ids to look up. Missing ids are skipped; duplicates are answered once.
    pub ids: Vec<TenantId>,
    /// Statuses to keep; empty keeps every status. A status appears at most once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub status: Vec<TenantStatus>,
}

impl GetTenantsRequest {
    /// A lookup of `ids` without a status filter.
    #[must_use]
    pub fn new(ids: impl Into<Vec<TenantId>>) -> Self {
        Self {
            ids: ids.into(),
            status: Vec::new(),
        }
    }

    /// Keeps only tenants in one of `status`.
    #[must_use]
    pub fn with_status(mut self, status: impl Into<Vec<TenantStatus>>) -> Self {
        self.status = status.into();
        self
    }

    /// Checks the bounds: at most [`MAX_GET_TENANTS_IDS`] ids, no repeated status.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` naming the field.
    pub fn validate(&self) -> Result<(), CanonicalError> {
        if self.ids.len() > MAX_GET_TENANTS_IDS {
            return Err(invalid_argument(
                "ids",
                format!("at most {MAX_GET_TENANTS_IDS} ids per request"),
                "TOO_MANY_IDS",
            ));
        }
        for (i, status) in self.status.iter().enumerate() {
            if self.status[..i].contains(status) {
                return Err(invalid_argument(
                    "status",
                    "a status appears at most once",
                    "DUPLICATE_STATUS",
                ));
            }
        }
        Ok(())
    }
}

/// Response of `get_tenants`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[non_exhaustive]
pub struct GetTenantsResponse {
    /// The tenants found. Order is not guaranteed; each tenant appears once.
    pub tenants: Vec<TenantInfo>,
}

impl GetTenantsResponse {
    /// Wraps the tenants found.
    #[must_use]
    pub fn new(tenants: Vec<TenantInfo>) -> Self {
        Self { tenants }
    }
}

/// Options of `get_ancestors`.
///
/// ```
/// use tenant_resolver_sdk::{BarrierMode, GetAncestorsOptions};
///
/// let opts = GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Ignore);
/// assert_eq!(opts.barrier_mode(), BarrierMode::Ignore);
/// ```
#[derive(
    Debug,
    Clone,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
    toolkit_contract::QueryParams,
)]
#[non_exhaustive]
pub struct GetAncestorsOptions {
    /// How barriers are handled during traversal; `respect` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    barrier_mode: Option<BarrierMode>,
}

impl GetAncestorsOptions {
    /// The default options: barriers respected.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Traverse through self-managed tenants or stop at them.
    #[must_use]
    pub fn with_barrier_mode(mut self, barrier_mode: BarrierMode) -> Self {
        self.barrier_mode = Some(barrier_mode);
        self
    }

    /// The barrier mode, `respect` when not set.
    #[must_use]
    pub fn barrier_mode(&self) -> BarrierMode {
        self.barrier_mode.unwrap_or_default()
    }
}

/// Response of `get_ancestors`: the requested tenant and its ancestor chain.
///
/// Given `Root -> Parent -> Child`, `get_ancestors(Child)` answers `tenant` =
/// Child and `ancestors` = `[Parent, Root]`. Not paged: its length is the depth
/// of the tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[non_exhaustive]
pub struct GetAncestorsResponse {
    /// The requested tenant (without name).
    pub tenant: TenantRef,
    /// Parent chain ordered from direct parent to root.
    /// Empty if the tenant is the root tenant or itself a barrier.
    pub ancestors: Vec<TenantRef>,
}

impl GetAncestorsResponse {
    /// The tenant and its ancestors, from the direct parent up.
    #[must_use]
    pub fn new(tenant: TenantRef, ancestors: Vec<TenantRef>) -> Self {
        Self { tenant, ancestors }
    }
}

/// Options of `is_ancestor`.
#[derive(
    Debug,
    Clone,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
    toolkit_contract::QueryParams,
)]
#[non_exhaustive]
pub struct IsAncestorOptions {
    /// How barriers are handled during traversal; `respect` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    barrier_mode: Option<BarrierMode>,
}

impl IsAncestorOptions {
    /// The default options: barriers respected.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Traverse through self-managed tenants or stop at them.
    #[must_use]
    pub fn with_barrier_mode(mut self, barrier_mode: BarrierMode) -> Self {
        self.barrier_mode = Some(barrier_mode);
        self
    }

    /// The barrier mode, `respect` when not set.
    #[must_use]
    pub fn barrier_mode(&self) -> BarrierMode {
        self.barrier_mode.unwrap_or_default()
    }
}

/// Response of `is_ancestor`. Not `Copy`, so that an owned field such as a
/// `String` can be added.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[non_exhaustive]
pub struct IsAncestorResponse {
    /// `true` when the first tenant is in the parent chain of the second.
    pub is_ancestor: bool,
}

impl IsAncestorResponse {
    /// Wraps the answer.
    #[must_use]
    pub fn new(is_ancestor: bool) -> Self {
        Self { is_ancestor }
    }
}

/// Options of `get_descendants`.
///
/// `status` filters what is emitted, not what is walked: a tenant that does not
/// match is left out but its subtree is still visited. It never applies to the
/// starting tenant. Barriers (`self_managed` under `respect`) prune.
///
/// ```
/// use tenant_resolver_sdk::{GetDescendantsOptions, TenantStatus};
///
/// let opts = GetDescendantsOptions::new()
///     .with_status([TenantStatus::Active])
///     .with_max_depth(2);
/// assert_eq!(opts.limit(), 500);
/// ```
#[derive(
    Debug,
    Clone,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
    toolkit_contract::QueryParams,
)]
#[non_exhaustive]
pub struct GetDescendantsOptions {
    /// Statuses to emit; empty emits every status.
    #[serde(default)]
    status: Vec<TenantStatus>,
    /// How barriers are handled during traversal; `respect` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    barrier_mode: Option<BarrierMode>,
    /// Deepest level emitted (`1` = direct children); unlimited when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_depth: Option<u32>,
    /// Page size, 1 to 5000; 500 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
    /// `next_cursor` of the previous page of the same query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cursor: Option<DescendantsCursor>,
}

impl GetDescendantsOptions {
    /// The default options: every status, barriers respected, unlimited depth,
    /// first page of the default size.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Emits only tenants in one of `status`.
    #[must_use]
    pub fn with_status(mut self, status: impl Into<Vec<TenantStatus>>) -> Self {
        self.status = status.into();
        self
    }

    /// Traverse through self-managed tenants or stop at them.
    #[must_use]
    pub fn with_barrier_mode(mut self, barrier_mode: BarrierMode) -> Self {
        self.barrier_mode = Some(barrier_mode);
        self
    }

    /// Emits tenants down to `max_depth` levels below the starting tenant.
    #[must_use]
    pub fn with_max_depth(mut self, max_depth: u32) -> Self {
        self.max_depth = Some(max_depth);
        self
    }

    /// Sets the page size.
    #[must_use]
    pub fn with_limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Continues after a previous page of the same query.
    #[must_use]
    pub fn with_cursor(mut self, cursor: DescendantsCursor) -> Self {
        self.cursor = Some(cursor);
        self
    }

    /// The status filter; empty emits every status.
    #[must_use]
    pub fn status(&self) -> &[TenantStatus] {
        &self.status
    }

    /// The barrier mode, `respect` when not set.
    #[must_use]
    pub fn barrier_mode(&self) -> BarrierMode {
        self.barrier_mode.unwrap_or_default()
    }

    /// The depth bound, `None` for unlimited.
    #[must_use]
    pub fn max_depth(&self) -> Option<u32> {
        self.max_depth
    }

    /// The page size, [`DEFAULT_DESCENDANTS_LIMIT`] when not set.
    #[must_use]
    pub fn limit(&self) -> u32 {
        self.limit.unwrap_or(DEFAULT_DESCENDANTS_LIMIT)
    }

    /// The cursor of the previous page, if any.
    #[must_use]
    pub fn cursor(&self) -> Option<&DescendantsCursor> {
        self.cursor.as_ref()
    }
}

/// One page of `get_descendants`.
///
/// It has the `items` and `page_info` of a platform page, and the starting
/// tenant beside them. Descendants come in pre-order with siblings ordered by
/// tenant id, continued from page to page. The parent of a descendant can be on
/// an earlier page; the status filter can leave it out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[non_exhaustive]
pub struct GetDescendantsPage {
    /// The starting tenant, on every page.
    pub tenant: TenantRef,
    /// The descendants of this page.
    pub items: Vec<TenantRef>,
    /// Where the walk continues.
    pub page_info: DescendantsPageInfo,
}

impl GetDescendantsPage {
    /// A page of `items` under `tenant`, answered to a request of page size
    /// `limit` ([`GetDescendantsOptions::limit`]).
    #[must_use]
    pub fn new(
        tenant: TenantRef,
        items: Vec<TenantRef>,
        next_cursor: Option<DescendantsCursor>,
        limit: u32,
    ) -> Self {
        Self {
            tenant,
            items,
            page_info: DescendantsPageInfo { next_cursor, limit },
        }
    }
}

/// The `page_info` of a [`GetDescendantsPage`]. The walk goes forward only:
/// there is no cursor to the previous page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[non_exhaustive]
pub struct DescendantsPageInfo {
    /// Pass it as the `cursor` of the same query for the next page; absent on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<DescendantsCursor>,
    /// The page size of the request: its `limit`, or the default.
    pub limit: u32,
}

#[cfg(feature = "rest-server")]
mod api_dto_markers {
    //! Tag traits `OperationBuilder` requires of request and response bodies.
    use toolkit::api::api_dto::{RequestApiDto, ResponseApiDto};

    impl RequestApiDto for super::GetTenantsRequest {}
    impl ResponseApiDto for super::GetTenantResponse {}
    impl ResponseApiDto for super::GetRootTenantResponse {}
    impl ResponseApiDto for super::GetTenantsResponse {}
    impl ResponseApiDto for super::GetAncestorsResponse {}
    impl ResponseApiDto for super::GetDescendantsPage {}
    impl ResponseApiDto for super::IsAncestorResponse {}
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "models_tests.rs"]
mod models_tests;
