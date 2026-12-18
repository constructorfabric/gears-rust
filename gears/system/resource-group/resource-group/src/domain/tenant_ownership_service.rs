//! Tenant-ownership read for in-process consumers.
//!
//! A thin adapter over `GroupService` implementing the SDK
//! `ResourceGroupTenantOwnership` trait: whether a tenant still owns a group
//! that keeps it from being deleted, without `AuthZ` enforcement. See the
//! trait's docs for why this read cannot be PEP-gated and why it must never
//! reach the tenant plane.

use std::sync::Arc;

use async_trait::async_trait;
use resource_group_sdk::ResourceGroupTenantOwnership;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

use crate::domain::group_service::GroupService;
use crate::domain::repo::GroupRepositoryTrait;
use crate::domain::type_catalog::TenantDeletionTypes;

/// Adapter exposing the tenant-ownership read through the SDK trait.
#[allow(unknown_lints, de0309_must_have_domain_model)]
pub struct RgTenantOwnershipService<GR: GroupRepositoryTrait> {
    group_service: Arc<GroupService<GR>>,
    types: Arc<dyn TenantDeletionTypes>,
}

impl<GR: GroupRepositoryTrait> RgTenantOwnershipService<GR> {
    /// Create a new `RgTenantOwnershipService` over the group store and the
    /// platform-wide read of group-type traits.
    #[must_use]
    pub fn new(group_service: Arc<GroupService<GR>>, types: Arc<dyn TenantDeletionTypes>) -> Self {
        Self {
            group_service,
            types,
        }
    }
}

#[async_trait]
impl<GR: GroupRepositoryTrait> ResourceGroupTenantOwnership for RgTenantOwnershipService<GR> {
    async fn has_blocking_groups(
        &self,
        _ctx: &PlatformSecurityContext,
        tenant_id: Uuid,
    ) -> Result<bool, CanonicalError> {
        // Bypass AuthZ: the answer must be the same whoever asks (see the
        // trait docs). The platform context selects the plane; it is never
        // consulted.
        let type_ids = self
            .group_service
            .tenant_group_types_unscoped(tenant_id)
            .await
            .map_err(CanonicalError::from)?;
        if type_ids.is_empty() {
            return Ok(false);
        }
        let exempt = self
            .types
            .exempt_from_tenant_deletion(&type_ids)
            .await
            .map_err(CanonicalError::from)?;
        let blocking = type_ids.iter().find(|type_id| !exempt.contains(*type_id));
        if let Some(type_id) = blocking {
            // Named for an operator only: the trait's answer names no group.
            tracing::debug!(%tenant_id, group_type = %type_id, "tenant owns a group that blocks its deletion");
        }
        Ok(blocking.is_some())
    }
}
