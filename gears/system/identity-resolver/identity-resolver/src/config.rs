//! Configuration of the identity resolver.

use std::ops::RangeInclusive;
use std::time::Duration;

use identity_resolver_sdk::MAX_REQUEST_BODY_BYTES;
use serde::Deserialize;

/// Default [`RestConfig::max_body_bytes`]: 64 KiB.
pub const DEFAULT_MAX_BODY_BYTES: usize = 64 * 1024;

/// Bounds of [`RestConfig::max_body_bytes`]: 5 KiB to 1 MiB. A lookup can have 100 ids,
/// and its request is still far smaller than the ceiling: a larger body is a misuse. The
/// floor leaves room for new fields.
pub const BODY_BYTES_BOUNDS: RangeInclusive<usize> = 5 * 1024..=1024 * 1024;

// Every allowed limit serves every request of the contract.
const _: () = assert!(*BODY_BYTES_BOUNDS.start() >= MAX_REQUEST_BODY_BYTES);

/// Default [`IdentityResolverConfig::plugin_timeout_ms`]: 5 seconds.
pub const DEFAULT_PLUGIN_TIMEOUT_MS: u64 = 5_000;

/// Bounds of [`IdentityResolverConfig::plugin_timeout_ms`]: 100 ms to 25 s. The
/// ceiling is below the 30 s after which the hosts end a request. So for a call with a
/// selected plugin the resolver and not the host says what happened. A call that also
/// selects the plugin waits for the selection first, for up to 10 s more. With a limit
/// above 20 s the host can then end that call first.
pub const PLUGIN_TIMEOUT_MS_BOUNDS: RangeInclusive<u64> = 100..=25_000;

/// Configuration of the gear.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IdentityResolverConfig {
    /// Selects the plugin: the one of this vendor with the lowest priority value. Not
    /// used with a REST wiring of `identity_resolver_api`: then the answers come from
    /// another process.
    pub vendor: String,

    /// How long the resolver waits for one call of the plugin, in milliseconds.
    /// After that the caller gets `ServiceUnavailable`. Not used with a REST wiring of
    /// `identity_resolver_api`: the timeout of that wiring bounds a call.
    pub plugin_timeout_ms: u64,

    /// What the gear serves to other processes.
    pub rest: RestConfig,
}

impl Default for IdentityResolverConfig {
    fn default() -> Self {
        Self {
            vendor: "constructorfabric".to_owned(),
            plugin_timeout_ms: DEFAULT_PLUGIN_TIMEOUT_MS,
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
        in_bounds(
            "rest.max_body_bytes",
            &self.rest.max_body_bytes,
            &BODY_BYTES_BOUNDS,
        )
    }

    /// [`Self::plugin_timeout_ms`] as a duration.
    #[must_use]
    pub const fn plugin_timeout(&self) -> Duration {
        Duration::from_millis(self.plugin_timeout_ms)
    }
}

/// The REST surface. It is off by default, so that a resolver that is embedded for the
/// gears of its own process cannot be reached or found by others. With it the gear is
/// listed in the service directory of its host.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RestConfig {
    /// Serve the contract under `/identity-resolver/v1`. The caller presents the token
    /// of a user. On a host with an API gateway everybody with a valid token can reach
    /// these routes.
    pub enabled: bool,

    /// Limit on the request body of each route. Above it the answer is `413`. 5 KiB to
    /// 1 MiB, default 64 KiB.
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
