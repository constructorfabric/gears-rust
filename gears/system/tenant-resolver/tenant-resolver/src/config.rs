//! Configuration for the tenant resolver gear.

use serde::Deserialize;
use tenant_resolver_sdk::MAX_GET_TENANTS_BODY_BYTES;

/// Default [`RestConfig::max_body_bytes`]: 64 KiB.
pub const DEFAULT_MAX_BODY_BYTES: usize = 64 * 1024;

// The default serves every lookup the contract accepts.
const _: () = assert!(DEFAULT_MAX_BODY_BYTES >= MAX_GET_TENANTS_BODY_BYTES);

/// Upper bound on [`RestConfig::max_body_bytes`]: 1 MiB. The largest lookup is
/// far smaller; a larger body is a misuse.
pub const MAX_BODY_BYTES_CEILING: usize = 1024 * 1024;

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
        self.rest.validate()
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

    /// Request body limit of `POST /tenants/lookup`; above it the answer is
    /// `413`. `1..=1 MiB`, default 64 KiB. With `enabled` at least
    /// [`MAX_GET_TENANTS_BODY_BYTES`] (39 051 bytes), so every lookup the
    /// contract accepts fits.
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

impl RestConfig {
    fn validate(&self) -> anyhow::Result<()> {
        if !(1..=MAX_BODY_BYTES_CEILING).contains(&self.max_body_bytes) {
            anyhow::bail!(
                "gears.tenant-resolver.config.rest.max_body_bytes must be between 1 and \
                 {MAX_BODY_BYTES_CEILING}"
            );
        }
        if self.enabled && self.max_body_bytes < MAX_GET_TENANTS_BODY_BYTES {
            anyhow::bail!(
                "gears.tenant-resolver.config.rest.max_body_bytes must be at least \
                 {MAX_GET_TENANTS_BODY_BYTES} when rest.enabled: the largest lookup the \
                 contract accepts"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "config_tests.rs"]
mod config_tests;
