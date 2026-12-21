// Created: 2026-04-16 by Constructor Tech
// @cpt-dod:cpt-cf-resource-group-dod-sdk-foundation-gear-scaffold:p1
//! Resource Group SDK
//!
//! This crate provides the public API for the `resource-group` gear:
//! - [`ResourceGroupApi`] (tenant plane, formerly `ResourceGroupClient`, still
//!   available under that name) and [`PlatformResourceGroupReadApi`] (platform
//!   plane, formerly `ResourceGroupReadHierarchy`) contracts; the boundary
//!   returns [`toolkit_canonical_errors::CanonicalError`] per [ADR 0005][adr].
//! - Their REST projections ([`rest`]): generated clients behind the
//!   `rest-client` feature, generated route registration behind `rest-server`.
//! - [`ResourceGroupTenantOwnership`] and [`ResourceGroupTenantCleanup`]:
//!   in-process traits for tenant-lifecycle callers.
//! - The RG base type `gts.cf.core.rg.group.v2~` and its placement traits
//!   ([`gts`]); RG type definitions live only in the types registry.
//! - Model types for groups and memberships
//! - [`ResourceGroupError`] — opt-in `From<CanonicalError>` projection
//!   (see [`error`]) plus its co-located wire vocabulary ([`field`],
//!   [`precondition`], [`reason`], [`gts`])
//! - `OData` filter field definitions (behind `odata` feature)
//!
//! [adr]: https://github.com/constructorfabric/gears-rust/blob/main/docs/arch/errors/ADR/0005-cpt-cf-adr-sdk-canonical-projection.md

#![forbid(unsafe_code)]
#![deny(rust_2018_idioms)]

toolkit_gts::declare_gts_inventory!();

pub mod api;
pub mod error;
pub mod field;
pub mod gts;
pub mod membership_guard;
pub mod models;
pub mod precondition;
pub mod reason;
pub mod rest;

// OData filter field definitions (feature-gated)
#[cfg(feature = "odata")]
pub mod odata;

// Re-export main types at crate root for convenience
pub use api::{
    PlatformResourceGroupReadApi, ResourceGroupApi, ResourceGroupClient,
    ResourceGroupTenantCleanup, ResourceGroupTenantOwnership, platform_resource_group_read_api_ir,
    resource_group_api_ir,
};
pub use error::ResourceGroupError;
pub use gts::{
    GROUP_MEMBERSHIP_TYPE_ID, GROUP_TYPE_ID, MembershipGuardSpecV1, TENANT_GROUP_TYPE_ID,
};
pub use membership_guard::{MembershipChange, MembershipGuardError, MembershipGuardV1};
pub use models::{
    CreateGroupRequest, GroupHierarchy, GroupHierarchyWithDepth, GtsTypePath,
    MAX_MEMBERSHIP_RESOURCE_ID_BYTES, ResourceGroup, ResourceGroupMembership,
    ResourceGroupWithDepth, UpdateGroupRequest,
};
pub use rest::{
    PlatformResourceGroupReadApiRest, ResourceGroupApiRest,
    platform_resource_group_read_api_rest_http_binding, resource_group_api_rest_http_binding,
};
#[cfg(feature = "rest-client")]
pub use rest::{
    PlatformResourceGroupReadApiRestClient, PlatformResourceGroupReadApiRestResolvingClient,
    ResourceGroupApiRestClient, ResourceGroupApiRestResolvingClient,
};
