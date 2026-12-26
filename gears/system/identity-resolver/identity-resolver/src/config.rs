//! Configuration of the identity resolver.

use std::ops::RangeInclusive;
use std::time::Duration;

use identity_resolver_sdk::{MAX_DIRECTORY_REQUEST_BODY_BYTES, MAX_REQUEST_BODY_BYTES};
use serde::Deserialize;

/// Default [`RestConfig::max_body_bytes`]: 64 KiB.
pub const DEFAULT_MAX_BODY_BYTES: usize = 64 * 1024;

/// Bounds of [`RestConfig::max_body_bytes`]: 1 KiB to 1 MiB. A request is far
/// smaller than the ceiling, and a larger body is a misuse. The floor leaves room
/// for new fields.
pub const BODY_BYTES_BOUNDS: RangeInclusive<usize> = 1024..=1024 * 1024;

/// The same with [`RestConfig::directory_enabled`], from 5 KiB: a lookup can have 100
/// ids.
pub const DIRECTORY_BODY_BYTES_BOUNDS: RangeInclusive<usize> = 5 * 1024..=1024 * 1024;

// Every allowed limit serves every request of the contracts that are served.
const _: () = assert!(*BODY_BYTES_BOUNDS.start() >= MAX_REQUEST_BODY_BYTES);
const _: () = assert!(*DIRECTORY_BODY_BYTES_BOUNDS.start() >= MAX_DIRECTORY_REQUEST_BODY_BYTES);

/// Default [`IdentityResolverConfig::plugin_timeout_ms`]: 5 seconds.
pub const DEFAULT_PLUGIN_TIMEOUT_MS: u64 = 5_000;

/// Bounds of [`IdentityResolverConfig::plugin_timeout_ms`]: 100 ms to 25 s. The
/// ceiling is below the 30 s after which the hosts end a request, so that the
/// resolver and not the host says what happened.
pub const PLUGIN_TIMEOUT_MS_BOUNDS: RangeInclusive<u64> = 100..=25_000;

/// Configuration of the gear.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IdentityResolverConfig {
    /// Selects the plugin for the complete facts: the one of this vendor with the lowest
    /// priority value.
    pub vendor: String,

    /// How long the resolver waits for one call of the plugin, in milliseconds.
    /// After that the caller gets `ServiceUnavailable`.
    pub plugin_timeout_ms: u64,

    /// The identity directory: what one viewer may see.
    pub directory: DirectoryConfig,

    /// What the gear serves to other processes.
    pub rest: RestConfig,
}

impl Default for IdentityResolverConfig {
    fn default() -> Self {
        Self {
            vendor: "constructorfabric".to_owned(),
            plugin_timeout_ms: DEFAULT_PLUGIN_TIMEOUT_MS,
            directory: DirectoryConfig::default(),
            rest: RestConfig::default(),
        }
    }
}

impl IdentityResolverConfig {
    /// Checks the configuration.
    ///
    /// # Errors
    ///
    /// A message that names the first invalid setting by its config path.
    pub fn validate(&self) -> anyhow::Result<()> {
        in_bounds(
            "plugin_timeout_ms",
            &self.plugin_timeout_ms,
            &PLUGIN_TIMEOUT_MS_BOUNDS,
        )?;
        let body_bounds = if self.rest.directory_enabled {
            &DIRECTORY_BODY_BYTES_BOUNDS
        } else {
            &BODY_BYTES_BOUNDS
        };
        in_bounds(
            "rest.max_body_bytes",
            &self.rest.max_body_bytes,
            body_bounds,
        )
    }

    /// The vendor of the plugin behind the identity directory: [`DirectoryConfig::vendor`], or
    /// [`Self::vendor`].
    #[must_use]
    pub fn directory_vendor(&self) -> &str {
        self.directory.vendor.as_deref().unwrap_or(&self.vendor)
    }

    /// [`Self::plugin_timeout_ms`] as a duration.
    #[must_use]
    pub const fn plugin_timeout(&self) -> Duration {
        Duration::from_millis(self.plugin_timeout_ms)
    }
}

/// The identity directory. Its records can come from another plugin than the complete
/// facts of the other contract.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DirectoryConfig {
    /// Selects the plugin of the identity directory. Without it the vendor is
    /// [`IdentityResolverConfig::vendor`].
    pub vendor: Option<String>,
}

/// The REST surface. Each contract has a switch of its own, and neither needs the other.
/// Both are off by default, so that a resolver that is embedded for the gears of its own
/// process cannot be reached or found by others. With one of them the gear is listed in
/// the service directory of its host.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RestConfig {
    /// Serve the complete facts (`IdentityResolverApi`) under `/identity-resolver/v1`. The
    /// caller presents the credential of a workload.
    pub enabled: bool,

    /// Serve the identity directory (`IdentityDirectoryApi`) under
    /// `/identity-resolver/v1/directory`. The caller presents the token of a user. On a
    /// host with an API gateway everybody with a valid token can reach these routes.
    pub directory_enabled: bool,

    /// Limit on the request body of each route. Above it the answer is `413`. 1 KiB to
    /// 1 MiB, with [`Self::directory_enabled`] from 5 KiB, default 64 KiB.
    pub max_body_bytes: usize,
}

impl Default for RestConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            directory_enabled: false,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }
}

impl RestConfig {
    /// Whether the gear serves at least one contract to other processes.
    #[must_use]
    pub const fn serves(&self) -> bool {
        self.enabled || self.directory_enabled
    }
}

fn in_bounds<T: PartialOrd + std::fmt::Display>(
    setting: &str,
    value: &T,
    bounds: &RangeInclusive<T>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        bounds.contains(value),
        "gears.identity-resolver.config.{setting} must be between {} and {}",
        bounds.start(),
        bounds.end()
    );
    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "config_tests.rs"]
mod config_tests;
