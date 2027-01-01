// Created: 2026-04-16 by Constructor Tech
// Updated: 2026-04-28 by Constructor Tech
// @cpt-begin:cpt-cf-resource-group-dod-sdk-foundation-sdk-models:p1:inst-full
// @cpt-dod:cpt-cf-resource-group-dod-sdk-foundation-sdk-models:p1
//! SDK model types for the resource-group gear.
//!
//! These types form the public contract between the resource-group gear
//! and its consumers. They use string-based GTS type paths (no surrogate
//! SMALLINT IDs). Their serde form is public API: `snake_case` keys and `type`
//! for the GTS code. The generated REST clients send and decode them directly.
//!
//! The routes accept the request types and return [`ResourceGroupMembership`]
//! as they are. The field docs of these three are therefore published, in the
//! `OpenAPI` document, and notes for Rust callers belong on the types;
//! `#[schema(as = ..., description = ...)]` keeps the published names and texts.
//!
//! A root group differs: its own JSON leaves `parent_id` out, while the routes
//! send an explicit `null`. They convert to the types of `rest::wire` for that,
//! and the types here decode both forms.

use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Maximum UTF-8 byte length of a membership's resource identifier.
///
/// On all backends, the limit leaves room in PostgreSQL's 2704-byte B-tree
/// entries (standard 8 KiB pages) for the group UUID, two-byte type key and
/// headers. The full GTS identifier is stored in the dictionary.
pub const MAX_MEMBERSHIP_RESOURCE_ID_BYTES: usize = 2600;

// -- GtsTypePath value object --

// @cpt-begin:cpt-cf-resource-group-algo-sdk-foundation-validate-gts-type-path:p1:inst-gts-val-1
/// Validated GTS type path value object.
///
/// A GTS type path follows the pattern `gts.<segment>~(<segment>~)*` where
/// each segment consists of lowercase alphanumeric characters, underscores,
/// and dots. Examples: `gts.cf.core.rg.group.v2~`, `gts.cf.core.rg.group.v2~cf.core.rg.tenant.v1~`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct GtsTypePath(String);

impl GtsTypePath {
    /// Create a new `GtsTypePath` from a raw string, applying validation.
    ///
    /// # Errors
    /// Returns an error if the string is empty or does not match the GTS
    /// type path format (including exceeding the 1024-char GTS ID limit).
    pub fn new(raw: impl Into<String>) -> Result<Self, String> {
        // @cpt-begin:cpt-cf-resource-group-algo-sdk-foundation-validate-gts-type-path:p1:inst-gts-val-2
        let raw = raw.into();
        let s = raw.trim().to_lowercase();
        // @cpt-end:cpt-cf-resource-group-algo-sdk-foundation-validate-gts-type-path:p1:inst-gts-val-2

        // @cpt-begin:cpt-cf-resource-group-algo-sdk-foundation-validate-gts-type-path:p1:inst-gts-val-3
        if s.is_empty() {
            // @cpt-begin:cpt-cf-resource-group-algo-sdk-foundation-validate-gts-type-path:p1:inst-gts-val-3a
            return Err("GTS type path must not be empty".to_owned());
            // @cpt-end:cpt-cf-resource-group-algo-sdk-foundation-validate-gts-type-path:p1:inst-gts-val-3a
        }
        // @cpt-end:cpt-cf-resource-group-algo-sdk-foundation-validate-gts-type-path:p1:inst-gts-val-3

        // @cpt-begin:cpt-cf-resource-group-algo-sdk-foundation-validate-gts-type-path:p1:inst-gts-val-4
        // Validate format using the canonical gts crate parser.
        // Each tilde-separated segment must be a valid GTS ID with 5+ tokens
        // (vendor.package.namespace.type.vMAJOR).
        if gts::GtsId::try_new(&s).is_err() {
            // @cpt-begin:cpt-cf-resource-group-algo-sdk-foundation-validate-gts-type-path:p1:inst-gts-val-4a
            return Err("Invalid GTS type path format".to_owned());
            // @cpt-end:cpt-cf-resource-group-algo-sdk-foundation-validate-gts-type-path:p1:inst-gts-val-4a
        }
        // @cpt-end:cpt-cf-resource-group-algo-sdk-foundation-validate-gts-type-path:p1:inst-gts-val-4

        // @cpt-begin:cpt-cf-resource-group-algo-sdk-foundation-validate-gts-type-path:p1:inst-gts-val-6
        // @cpt-begin:cpt-cf-resource-group-algo-sdk-foundation-validate-gts-type-path:p1:inst-gts-val-7
        Ok(Self(s))
        // @cpt-end:cpt-cf-resource-group-algo-sdk-foundation-validate-gts-type-path:p1:inst-gts-val-7
        // @cpt-end:cpt-cf-resource-group-algo-sdk-foundation-validate-gts-type-path:p1:inst-gts-val-6
    }

    /// Return the inner string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for GtsTypePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<GtsTypePath> for String {
    fn from(p: GtsTypePath) -> Self {
        p.0
    }
}

impl TryFrom<String> for GtsTypePath {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::new(s)
    }
}

impl AsRef<str> for GtsTypePath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}
// @cpt-end:cpt-cf-resource-group-algo-sdk-foundation-validate-gts-type-path:p1:inst-gts-val-1

// -- Group --

/// Hierarchy context for a resource group.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct GroupHierarchy {
    /// Parent group ID (null for root groups).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<Uuid>,
    /// Tenant scope.
    pub tenant_id: Uuid,
}

/// Hierarchy context for a resource group with depth information.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct GroupHierarchyWithDepth {
    /// Parent group ID (null for root groups).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<Uuid>,
    /// Tenant scope.
    pub tenant_id: Uuid,
    /// Relative distance from reference group.
    pub depth: i32,
}

/// A resource group entity.
///
/// Group responses do NOT include `created_at`/`updated_at` (per DESIGN).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ResourceGroup {
    /// Group identifier.
    pub id: Uuid,
    /// GTS chained type code (e.g. `gts.cf.core.rg.group.v2~cf.core.rg.tenant.v1~`).
    #[serde(rename = "type")]
    pub code: String,
    /// Display name.
    pub name: String,
    /// Hierarchy context.
    pub hierarchy: GroupHierarchy,
    /// Type-specific metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

/// A resource group entity with depth information (for hierarchy queries).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ResourceGroupWithDepth {
    /// Group identifier.
    pub id: Uuid,
    /// GTS chained type code (e.g. `gts.cf.core.rg.group.v2~cf.core.rg.tenant.v1~`).
    #[serde(rename = "type")]
    pub code: String,
    /// Display name.
    pub name: String,
    /// Hierarchy context with depth.
    pub hierarchy: GroupHierarchyWithDepth,
    /// Type-specific metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

/// Request body for creating a new resource group.
///
/// `code` and `name` are the only fields the API contract marks `required`
/// (`type` and `name` in the `CreateGroupRequest` `OpenAPI` schema); every
/// other field is optional. The struct is `#[non_exhaustive]`, so build it
/// through [`CreateGroupRequest::new`] and the `with_*` setters rather than
/// a struct literal -- the same pattern used by
/// `directory::ServiceInstanceInfo`. That keeps a future optional field
/// (as `tenant_id` was when it was added here) from breaking every existing
/// call site the way a struct literal would.
///
/// # Target tenant
///
/// Without a `tenant_id`, the tenant scope is derived from the caller's own
/// `SecurityContext`. If it is present and different from the caller's own
/// tenant, the create succeeds only when the caller's `create`-action
/// `AccessScope` actually covers the target tenant (platform-admin /
/// onboarding use case); otherwise the request is rejected.
///
/// It is rejected for tenant-typed groups (`code` starting with a configured
/// tenant-type prefix, default `TENANT_GROUP_TYPE_ID`): their effective tenant
/// is always `group.id`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "rest-server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "rest-server", schema(
    as = CreateGroupDto,
    description = "REST DTO for creating a new resource group."
))]
#[non_exhaustive]
pub struct CreateGroupRequest {
    /// Optional caller-supplied ID. If omitted, the server generates a UUID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Uuid>,
    /// GTS chained type path. Must have prefix `gts.cf.core.rg.group.v2~`.
    #[serde(rename = "type")]
    pub code: String,
    /// Display name (1..255 characters).
    pub name: String,
    /// Parent group ID (null for root groups).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<Uuid>,
    /// Optional target tenant for the created group.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<Uuid>,
    /// Type-specific metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

impl CreateGroupRequest {
    /// Start a create request for the required `code` (GTS chained type
    /// code) and `name`. Every optional field defaults to `None`; chain the
    /// `with_*` setters to populate them.
    #[must_use]
    pub fn new(code: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: None,
            code: code.into(),
            name: name.into(),
            parent_id: None,
            tenant_id: None,
            metadata: None,
        }
    }

    /// Set the caller-supplied ID (used by seeding for stable identity).
    #[must_use]
    pub fn with_id(mut self, id: Option<Uuid>) -> Self {
        self.id = id;
        self
    }

    /// Set the parent group ID (`None` for a root group).
    #[must_use]
    pub fn with_parent_id(mut self, parent_id: Option<Uuid>) -> Self {
        self.parent_id = parent_id;
        self
    }

    /// Set the target tenant for the created group. See "Target tenant" on
    /// the type for the scoping and rejection rules.
    #[must_use]
    pub fn with_tenant_id(mut self, tenant_id: Option<Uuid>) -> Self {
        self.tenant_id = tenant_id;
        self
    }

    /// Set the type-specific metadata.
    #[must_use]
    pub fn with_metadata(mut self, metadata: Option<serde_json::Value>) -> Self {
        self.metadata = metadata;
        self
    }
}

/// Request body for updating a resource group (full replacement via PUT).
///
/// **The group's type is immutable after creation.** A group cannot be
/// converted between tenant-typed and non-tenant-typed (or between any two
/// distinct GTS types) — the request payload deliberately does not carry a
/// `type` / `code` field. To change semantics, delete the old group and
/// create a new one. RG type *definitions* are owned by the types registry.
///
/// Reparenting is allowed only within the same tenant scope; cross-tenant moves
/// are rejected by the service layer. `parent_id: None` moves a group to root
/// and `metadata: None` clears the metadata. Both are sent as an explicit
/// `null`, as the published schema requires.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "rest-server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "rest-server",
    schema(as = UpdateGroupDto, description = UPDATE_GROUP_DESCRIPTION)
)]
pub struct UpdateGroupRequest {
    /// Display name (1..255 characters).
    pub name: String,
    /// Parent group ID (`null` for root groups).
    #[cfg_attr(feature = "rest-server", schema(required))]
    pub parent_id: Option<Uuid>,
    /// Type-specific metadata (`null` to clear).
    #[cfg_attr(feature = "rest-server", schema(required))]
    pub metadata: Option<serde_json::Value>,
}

/// Published description of [`UpdateGroupRequest`].
#[cfg(feature = "rest-server")]
const UPDATE_GROUP_DESCRIPTION: &str = "\
REST DTO for updating a resource group (full replacement via PUT).

**The group's GTS type is immutable after creation.** The payload
deliberately does not carry a `type` field \u{2014} to change a group's type,
delete the existing group and create a new one. See the SDK
`UpdateGroupRequest` doc for the full rationale.

Every replaceable field is **required** so an omitted field cannot be
confused with \"preserve previous value\". Nullable fields (`parent_id`,
`metadata`) must be sent explicitly as `null` to clear them \u{2014} for
example, moving a group to root requires `\"parent_id\": null`, not an
omitted key.";

// -- Membership --

/// A membership link between a resource and a group.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "rest-server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "rest-server", schema(
    as = MembershipDto,
    description = "REST DTO for membership representation.\n\nMembership responses do NOT include `tenant_id` (derived from group)."
))]
pub struct ResourceGroupMembership {
    /// Group identifier.
    pub group_id: Uuid,
    /// GTS type path of the resource type.
    pub resource_type: String,
    /// Resource identifier.
    pub resource_id: String,
}

// @cpt-dod:cpt-cf-resource-group-dod-testing-sdk-models:p1
// @cpt-dod:cpt-cf-resource-group-dod-testing-odata-dto:p1
#[cfg(test)]
#[path = "models_tests.rs"]
mod models_tests;

// @cpt-end:cpt-cf-resource-group-dod-sdk-foundation-sdk-models:p1:inst-full
