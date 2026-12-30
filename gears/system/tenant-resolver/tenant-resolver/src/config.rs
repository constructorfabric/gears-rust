//! Configuration for the tenant resolver gear.

use serde::Deserialize;
use tenant_resolver_sdk::MAX_GET_TENANTS_REQUEST_BYTES;

/// Default [`RestConfig::max_body_bytes`]: 64 KiB.
pub const DEFAULT_MAX_BODY_BYTES: usize = 64 * 1024;

const _: () = assert!(DEFAULT_MAX_BODY_BYTES >= MAX_GET_TENANTS_REQUEST_BYTES);

/// Gear configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TenantResolverConfig {
    /// Vendor selector used to pick a plugin implementation.
    ///
    /// The gear queries types-registry for plugin instances matching
    /// this vendor and selects the one with lowest priority.
    pub vendor: String,

    /// The REST surface (`/tenant-resolver/v1/platform`).
    pub rest: RestConfig,
}

impl Default for TenantResolverConfig {
    fn default() -> Self {
        Self {
            vendor: "constructorfabric".to_owned(),
            rest: RestConfig::default(),
        }
    }
}

impl TenantResolverConfig {
    /// Checks the configuration.
    ///
    /// # Errors
    ///
    /// A message naming the first invalid setting by its config path.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.rest.max_body_bytes > 0,
            "gears.tenant-resolver.config.rest.max_body_bytes must be positive"
        );
        anyhow::ensure!(
            !self.rest.enabled || self.rest.max_body_bytes >= MAX_GET_TENANTS_REQUEST_BYTES,
            "gears.tenant-resolver.config.rest.max_body_bytes must be at least {MAX_GET_TENANTS_REQUEST_BYTES} when REST is enabled to fit a full SDK lookup"
        );
        Ok(())
    }
}

/// The REST surface. Off by default: only the instance that plays the remote
/// tenant resolver role serves the contract and is advertised in the
/// directory; an embedded resolver is neither reachable nor discoverable.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RestConfig {
    /// Serve `/tenant-resolver/v1/platform` and advertise this gear in the directory.
    pub enabled: bool,

    /// Body limit for `POST /tenants/lookup`, in bytes (default 64 KiB).
    /// With REST enabled, at least [`MAX_GET_TENANTS_REQUEST_BYTES`].
    /// Larger bodies receive `413` even if the id count is valid.
    pub max_body_bytes: usize,
}

impl Default for RestConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "config_tests.rs"]
mod config_tests;
