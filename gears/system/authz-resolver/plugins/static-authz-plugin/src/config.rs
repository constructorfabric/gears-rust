//! Configuration for the static `AuthZ` resolver plugin.

use authz_resolver_sdk::plugin_api::BatchConcurrencyConfig;
use serde::Deserialize;

/// Plugin configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StaticAuthZPluginConfig {
    /// Vendor name for GTS instance registration.
    pub vendor: String,

    /// Plugin priority (lower = higher priority).
    pub priority: i16,

    /// Bounds of batch fan-out: items per batch at once and items in flight
    /// across all batches.
    pub batch: BatchConcurrencyConfig,
}

impl Default for StaticAuthZPluginConfig {
    fn default() -> Self {
        Self {
            vendor: "constructorfabric".to_owned(),
            priority: 100,
            batch: BatchConcurrencyConfig::default(),
        }
    }
}
