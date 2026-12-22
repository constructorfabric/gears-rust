// Created: 2026-04-16 by Constructor Tech
//! GTS schema definitions for the Resource Group type system.

use toolkit_gts::PluginV1;
use toolkit_gts::gts_id;
use toolkit_gts::local::gts_type_schema;

/// Type-level traits of a Resource Group type: the membership schema used by
/// new groups, and whether its groups keep their tenant from being deleted.
///
/// The traits schema is closed (`additionalProperties: false`): a derived
/// type can narrow these traits but cannot declare traits of its own. Being
/// closed from the start is what lets it grow: the types registry admits a
/// later optional trait as a compatible revision of this base, whereas adding
/// one to an open traits schema, or closing an open one, needs a new major.
/// That is why the base moved from `v1~` to `v2~` to declare
/// `blocks_tenant_deletion`.
#[derive(schemars::JsonSchema, serde::Serialize, toolkit_gts::GtsTraitsSchema)]
#[serde(deny_unknown_fields)]
pub struct ResourceGroupTypeTraitsV2 {
    /// GTS ID of a concrete membership schema.
    #[schemars(extend("x-gts-type-ref" = GROUP_MEMBERSHIP_TYPE_ID))]
    pub membership_type: String,
    /// Whether a group of this type keeps its tenant from being soft-deleted. true (the default): a tenant that still owns such a group is refused deletion until the group is removed. false: the type's owner removes every group of the type itself when the tenant is hard-deleted, so the group is bookkeeping, not something the tenant still owns. Only the type's publisher sets it; groups of a type the registry does not resolve as a global type always block.
    #[serde(default = "blocks_tenant_deletion_by_default")]
    pub blocks_tenant_deletion: bool,
}

/// Default of [`ResourceGroupTypeTraitsV2::blocks_tenant_deletion`]: a type
/// that says nothing keeps its tenant from being deleted.
const fn blocks_tenant_deletion_by_default() -> bool {
    true
}

/// Abstract GTS base type for Resource Group types: `gts.cf.core.rg.group.v2~`.
///
/// The persisted types registry is the only catalogue of RG types. Owners
/// publish derived types (`gts.cf.core.rg.group.v2~<vendor>...~`) before
/// application `init`; resource-group publishes this base.
///
/// Concrete types fix the `membership_type` trait with a string `const`.
/// Narrowing `parent_type`, `metadata` and membership `resource_type` is
/// optional. RG enforces the published schema and does not check that it
/// narrows anything. The bases allow root
/// placement, any RG parent type and any active concrete member type.
///
/// "Is this type a tenant?" is **not** a trait — it is derived from the type
/// code: any type whose GTS chain starts with one of the configured tenant
/// type prefixes (default: [`TENANT_GROUP_TYPE_ID`]) is a tenant type.
///
#[gts_type_schema(
    dir_path = "schemas",
    type_id = gts_id!("cf.core.rg.group.v2~"),
    description = "Resource group placement, membership schema and metadata",
    properties = "id,metadata,parent_type",
    traits_schema = inline(ResourceGroupTypeTraitsV2),
    base = true,
    gts_abstract = true
)]
#[schemars(extend("required" = ["parent_type"]))]
pub struct ResourceGroupTypeV2<M> {
    /// GTS type path (schema identifier).
    pub id: gts::GtsInstanceId,
    /// The group's type-specific metadata; constrained by derived types.
    pub metadata: M,
    /// Actual parent's GTS type, or null when the group is a root.
    #[schemars(extend("x-gts-type-ref" = GROUP_TYPE_ID))]
    pub parent_type: Option<String>,
}

/// Resource type checked against the schema bound to the target group.
#[gts_type_schema(
    dir_path = "schemas",
    type_id = gts_id!("cf.core.rg.group_membership.v1~"),
    description = "Allowed resource types for group membership",
    properties = "gts_type",
    base = true,
    gts_abstract = true
)]
pub struct ResourceGroupMembershipV1 {
    /// GTS type of the candidate member resource.
    #[serde(rename = "resource_type")]
    #[schemars(with = "String", extend("x-gts-type-ref" = "gts.*"))]
    pub gts_type: gts::GtsTypeId,
}

/// GTS type definition for membership-guard instances.
///
/// A gear that wants a say in which memberships RG admits registers an
/// instance of this type and a scoped [`crate::MembershipGuardV1`] client
/// under the same instance id. Every registered instance is consulted on
/// every membership addition; `vendor` and `priority` are recorded but play
/// no part in selection. See [`crate::membership_guard`] for the full
/// contract.
///
/// # Instance ID Format
///
/// ```text
/// gts.cf.toolkit.plugins.plugin.v1~cf.core.rg.membership_guard.v1~<vendor>.<package>.<namespace>.<type>.v<MAJOR>
/// ```
#[derive(Default)]
#[gts_type_schema(
    dir_path = "schemas",
    base = PluginV1,
    type_id = gts_id!("cf.toolkit.plugins.plugin.v1~cf.core.rg.membership_guard.v1~"),
    description = "Resource Group membership guard specification",
    properties = "",
)]
pub struct MembershipGuardSpecV1;

/// GTS type ID of the base group schema, used for group authorization and errors.
///
/// Lands in `CanonicalError::{NotFound,AlreadyExists}.ctx.resource_type`
/// for every group-attributable error and backs the impl crate's
/// `#[resource_error("…")]` REST marker. The macro literal there cannot
/// reference this const (proc-macros can't resolve consts), so the
/// round-trip tests in [`crate::error`] assert the two stay equal.
///
/// Match it against the resource-scoped projection variants
/// ([`crate::ResourceGroupError::NotFound`] /
/// [`crate::ResourceGroupError::AlreadyExists`]).
pub const GROUP_TYPE_ID: &str = <ResourceGroupTypeV2<()> as gts::GtsSchema>::TYPE_ID;

/// GTS type ID of the base membership schema, used for membership authorization.
pub const GROUP_MEMBERSHIP_TYPE_ID: &str = <ResourceGroupMembershipV1 as gts::GtsSchema>::TYPE_ID;

/// GTS type ID of the default tenant group.
///
/// Any RG type whose code **starts with** a configured tenant-type path is
/// considered a tenant type — creating a group of such a type starts a new
/// tenant scope (`tenant_id = group.id`). Non-tenant types inherit
/// `tenant_id` from their parent. There is no explicit `is_tenant` boolean on
/// the type record; the prefix is the single source of truth.
///
/// This constant is the default of the resource-group gear's
/// `tenant_type_paths` and the rg-tr-plugin's `tenant_types` config; a
/// deployment with its own vendor overrides both lists (e.g.
/// `gts.cf.core.rg.group.v2~acme.core._.tenant.v1~`).
///
/// Owners publish the tenant RG type through Types Registry and allow a
/// `null` parent type where root tenants are supported.
pub const TENANT_GROUP_TYPE_ID: &str = gts_id!("cf.core.rg.group.v2~cf.core.rg.tenant.v1~");

#[cfg(test)]
#[path = "gts_tests.rs"]
mod gts_tests;
