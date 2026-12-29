//! Configuration for the `AuthN` resolver.

use serde::Deserialize;

/// Default [`RestConfig::max_body_bytes`]: 64 KiB.
pub const DEFAULT_MAX_BODY_BYTES: usize = 64 * 1024;

/// Configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuthNResolverConfig {
    /// Vendor selector used to pick a plugin implementation.
    ///
    /// The resolver queries types-registry for plugin instances matching
    /// this vendor and selects the one with lowest priority.
    pub vendor: String,

    /// The REST surface (`/authn-resolver/v1`).
    pub rest: RestConfig,
}

impl Default for AuthNResolverConfig {
    fn default() -> Self {
        Self {
            vendor: "constructorfabric".to_owned(),
            rest: RestConfig::default(),
        }
    }
}

impl AuthNResolverConfig {
    /// Check the configuration.
    ///
    /// # Errors
    ///
    /// A message naming the first invalid setting by its config path.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.rest.max_body_bytes > 0,
            "gears.authn-resolver.config.rest.max_body_bytes must be positive"
        );
        Ok(())
    }
}

/// The REST surface is off by default. Enabling it mounts the internal
/// routes and advertises the resolver, including when embedded in another host.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RestConfig {
    /// Serve `/authn-resolver/v1` and advertise this gear in the directory.
    pub enabled: bool,

    /// Body limit for both routes, in bytes (default 64 KiB).
    /// Larger bodies receive `413` before credential checks.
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
