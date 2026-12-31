//! Configuration for the single-tenant resolver plugin.

use serde::Deserialize;
use toolkit_security::constants::DEFAULT_TENANT_ID;
use uuid::Uuid;

/// Name of the served tenant when the configuration sets none.
pub const DEFAULT_TENANT_NAME: &str = "Default";

/// Plugin configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SingleTenantTrPluginConfig {
    /// Vendor name for GTS instance registration.
    pub vendor: String,

    /// Plugin priority (lower = higher priority).
    /// Set to 1000 so `static_tr_plugin` (priority 100) wins when both are enabled.
    pub priority: i16,

    /// Id of the one tenant this plugin serves (default
    /// `toolkit_security::constants::DEFAULT_TENANT_ID`). Any other id does
    /// not exist.
    pub tenant_id: Uuid,

    /// Name of the served tenant (default `"Default"`).
    pub name: String,
}

impl Default for SingleTenantTrPluginConfig {
    fn default() -> Self {
        Self {
            vendor: "constructorfabric".to_owned(),
            priority: 1000,
            tenant_id: DEFAULT_TENANT_ID,
            name: DEFAULT_TENANT_NAME.to_owned(),
        }
    }
}
