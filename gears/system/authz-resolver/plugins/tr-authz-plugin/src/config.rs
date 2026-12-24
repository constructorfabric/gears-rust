//! Configuration for the TR `AuthZ` resolver plugin.

use authz_resolver_sdk::plugin_api::BatchConcurrencyConfig;
use serde::Deserialize;

/// Plugin configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TrAuthZPluginConfig {
    /// Vendor name for GTS instance registration.
    pub vendor: String,

    /// Plugin priority (lower = higher priority).
    pub priority: i16,

    /// Bounds of batch fan-out: items per batch at once and items in flight
    /// across all batches.
    pub batch: BatchConcurrencyConfig,
}

impl Default for TrAuthZPluginConfig {
    fn default() -> Self {
        Self {
            vendor: "constructorfabric".to_owned(),
            priority: 50,
            batch: BatchConcurrencyConfig::default(),
        }
    }
}
