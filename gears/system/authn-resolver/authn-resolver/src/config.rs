//! Configuration for the `AuthN` resolver.

use serde::Deserialize;

/// Default [`RestConfig::max_body_bytes`]: 64 KiB.
pub const DEFAULT_MAX_BODY_BYTES: usize = 64 * 1024;

/// Upper bound on [`RestConfig::max_body_bytes`]: 1 MiB. A token or a pair of
/// client credentials is far smaller; a larger body is a misuse.
pub const MAX_BODY_BYTES_CEILING: usize = 1024 * 1024;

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
        self.rest.validate()
    }
}

/// The REST surface. Off by default: only the instance that plays the remote
/// `AuthN` role serves the contract and is advertised in the directory; an
/// embedded resolver is neither reachable nor discoverable.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RestConfig {
    /// Serve `/authn-resolver/v1` and advertise this gear in the directory.
    pub enabled: bool,

    /// Request body limit of both routes; above it the answer is `413`.
    /// `1..=1 MiB`, default 64 KiB.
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
                "gears.authn-resolver.config.rest.max_body_bytes must be between 1 and {MAX_BODY_BYTES_CEILING}"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "config_tests.rs"]
mod config_tests;
