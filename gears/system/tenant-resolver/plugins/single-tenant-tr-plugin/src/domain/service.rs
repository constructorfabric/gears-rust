//! Domain service for the single-tenant resolver plugin.

use tenant_resolver_sdk::{TenantId, TenantInfo, TenantStatus, tenant_not_found};
use toolkit_canonical_errors::CanonicalError;
use toolkit_macros::domain_model;

use crate::config::SingleTenantTrPluginConfig;

/// Single-tenant resolver service.
///
/// Serves exactly one tenant, taken from the configuration: active, the root
/// (no parent), not self-managed. Any other id does not exist. Nothing is
/// taken from the caller's context.
#[domain_model]
pub struct Service {
    /// The one tenant.
    pub(super) tenant: TenantInfo,
}

impl Service {
    /// The service of the tenant `cfg` configures.
    ///
    /// # Errors
    ///
    /// When the configured `tenant_id` is the nil UUID, which is not a tenant.
    pub fn from_config(cfg: &SingleTenantTrPluginConfig) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !cfg.tenant_id.is_nil(),
            "single-tenant-tr-plugin: tenant_id must not be the nil UUID"
        );
        Ok(Self {
            tenant: TenantInfo::new(
                TenantId(cfg.tenant_id),
                cfg.name.clone(),
                TenantStatus::Active,
            ),
        })
    }

    /// The served tenant when `id` is its id.
    ///
    /// # Errors
    ///
    /// A tenant `NotFound` for any other id.
    pub(super) fn tenant(&self, id: TenantId) -> Result<&TenantInfo, CanonicalError> {
        if id == self.tenant.id {
            Ok(&self.tenant)
        } else {
            Err(tenant_not_found(id))
        }
    }
}
