//! Group response bodies of RG's routes, on both planes.
//!
//! They differ from the SDK models in one point: the `parent_id` of a root group
//! is an explicit `null`, where [`ResourceGroup`]'s own JSON leaves the key out.
//! Both forms are released API, so neither can take the other's. The type names
//! and docs are published as `OpenAPI` components.
//!
//! Hidden from the docs: this is the gear's server side, not consumer API.

use toolkit::api::api_dto::{RequestApiDto, ResponseApiDto};
use uuid::Uuid;

use crate::models::{
    CreateGroupRequest, GroupHierarchy, GroupHierarchyWithDepth, ResourceGroup,
    ResourceGroupMembership, ResourceGroupWithDepth, UpdateGroupRequest,
};

/// REST DTO for hierarchy context in group responses.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
pub struct HierarchyDto {
    /// Parent group ID (null for root groups).
    #[schema(required)]
    pub parent_id: Option<Uuid>,
    /// Tenant scope.
    pub tenant_id: Uuid,
}

/// REST DTO for hierarchy context with depth in group responses.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
pub struct HierarchyWithDepthDto {
    /// Parent group ID (null for root groups).
    #[schema(required)]
    pub parent_id: Option<Uuid>,
    /// Tenant scope.
    pub tenant_id: Uuid,
    /// Relative distance from reference group.
    pub depth: i32,
}

/// REST DTO for resource group representation.
///
/// Group responses do NOT include `created_at`/`updated_at` (per DESIGN).
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
pub struct GroupDto {
    /// Group identifier.
    pub id: Uuid,
    /// GTS chained type path.
    #[serde(rename = "type")]
    pub type_path: String,
    /// Display name.
    pub name: String,
    /// Hierarchy context.
    pub hierarchy: HierarchyDto,
    /// Type-specific metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

/// REST DTO for resource group with depth (hierarchy queries).
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
pub struct GroupWithDepthDto {
    /// Group identifier.
    pub id: Uuid,
    /// GTS chained type path.
    #[serde(rename = "type")]
    pub type_path: String,
    /// Display name.
    pub name: String,
    /// Hierarchy context with depth.
    pub hierarchy: HierarchyWithDepthDto,
    /// Type-specific metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

// The conversions name every field, so a field added to a model does not
// compile until the wire decides about it.

impl From<ResourceGroup> for GroupDto {
    fn from(group: ResourceGroup) -> Self {
        let ResourceGroup {
            id,
            code,
            name,
            hierarchy,
            metadata,
        } = group;
        let GroupHierarchy {
            parent_id,
            tenant_id,
        } = hierarchy;
        Self {
            id,
            type_path: code,
            name,
            hierarchy: HierarchyDto {
                parent_id,
                tenant_id,
            },
            metadata,
        }
    }
}

impl From<ResourceGroupWithDepth> for GroupWithDepthDto {
    fn from(group: ResourceGroupWithDepth) -> Self {
        let ResourceGroupWithDepth {
            id,
            code,
            name,
            hierarchy,
            metadata,
        } = group;
        let GroupHierarchyWithDepth {
            parent_id,
            tenant_id,
            depth,
        } = hierarchy;
        Self {
            id,
            type_path: code,
            name,
            hierarchy: HierarchyWithDepthDto {
                parent_id,
                tenant_id,
                depth,
            },
            metadata,
        }
    }
}

// The SDK models `toolkit::api::OperationBuilder` admits as bodies.
impl ResponseApiDto for ResourceGroupMembership {}
impl RequestApiDto for CreateGroupRequest {}
impl RequestApiDto for UpdateGroupRequest {}
