//! Options of the out-of-process client (authn-resolver DESIGN §4.1): the SDK cache.
//!
//! Until the `consumes` wiring carries options (#6106), `#[toolkit::consumes]`
//! builds the resolving client with [`AuthNClientOptions::default`];
//! `with_options` is for manual construction and tests. Durations use
//! humantime (`"30s"`, `"1h"`).

use std::time::Duration;

use serde::Deserialize;

/// Upper bound on every entry and in-flight limit.
const MAX_ENTRIES: usize = 100_000;
/// Upper bound on the inbound load limit.
const MAX_IN_FLIGHT: usize = 4096;
/// Upper bound on every duration.
const MAX_DURATION: Duration = Duration::from_hours(24);

/// Options of the out-of-process `AuthN` client.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct AuthNClientOptions {
    /// The SDK cache.
    pub cache: CacheSettings,
}

/// The SDK cache, per operation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct CacheSettings {
    /// `authenticate` results.
    pub inbound: InboundCacheSettings,
    /// `exchange_client_credentials` results.
    pub s2s: S2sCacheSettings,
}

/// Reuse of `authenticate` results. A result is reused for at most the
/// plugin's `MaxAge`, never past `expires_at`, and never longer than
/// [`max_ttl`](Self::max_ttl).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
#[allow(
    clippy::struct_field_names,
    reason = "the names are the documented config keys (SDK README, Options)"
)]
pub struct InboundCacheSettings {
    /// Freshness ceiling; `0` = do not cache, which also turns off the
    /// sharing of concurrent calls and [`max_in_flight`](Self::max_in_flight).
    /// Default 300s (the plugin ceiling: in practice the plugin decides).
    #[serde(with = "humantime_serde")]
    pub max_ttl: Duration,
    /// Stored entries, `1..=100_000`. Default 10 000.
    pub max_entries: usize,
    /// Concurrent validations, `1..=4096`, while the cache is on. Default 256.
    pub max_in_flight: usize,
}

impl Default for InboundCacheSettings {
    fn default() -> Self {
        Self {
            max_ttl: Duration::from_secs(300),
            max_entries: 10_000,
            max_in_flight: 256,
        }
    }
}

/// Reuse of `exchange_client_credentials` results.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct S2sCacheSettings {
    /// Freshness ceiling; `0` = do not cache. Default 1h.
    #[serde(with = "humantime_serde")]
    pub max_ttl: Duration,
    /// Stored entries, in-flight loads and backoff records together,
    /// `1..=100_000`. Default 1024.
    pub max_entries: usize,
    /// Margin before expiry. Default 30s.
    #[serde(with = "humantime_serde")]
    pub safety_margin: Duration,
    /// First backoff after an error or a rejection. Default 1s.
    #[serde(with = "humantime_serde")]
    pub min_backoff: Duration,
    /// Longest backoff. Default 60s.
    #[serde(with = "humantime_serde")]
    pub max_backoff: Duration,
    /// Bound on one load; on expiry it fails with `ServiceUnavailable`.
    /// Default 30s.
    #[serde(with = "humantime_serde")]
    pub acquisition_timeout: Duration,
}

impl Default for S2sCacheSettings {
    fn default() -> Self {
        Self {
            max_ttl: Duration::from_hours(1),
            max_entries: 1024,
            safety_margin: Duration::from_secs(30),
            min_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(60),
            acquisition_timeout: Duration::from_secs(30),
        }
    }
}

/// An invalid option, named by its path.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{field}: {rule}")]
pub struct AuthNClientOptionsError {
    /// The option, e.g. `cache.s2s.max_backoff`.
    pub field: &'static str,
    /// What it must be.
    pub rule: &'static str,
}

const fn invalid(field: &'static str, rule: &'static str) -> AuthNClientOptionsError {
    AuthNClientOptionsError { field, rule }
}

impl AuthNClientOptions {
    /// Check the options.
    ///
    /// # Errors
    ///
    /// [`AuthNClientOptionsError`] naming the first invalid option.
    pub fn validate(&self) -> Result<(), AuthNClientOptionsError> {
        let inbound = &self.cache.inbound;
        if inbound.max_ttl > MAX_DURATION {
            return Err(invalid("cache.inbound.max_ttl", "at most 24h"));
        }
        if !(1..=MAX_ENTRIES).contains(&inbound.max_entries) {
            return Err(invalid("cache.inbound.max_entries", "between 1 and 100000"));
        }
        if !(1..=MAX_IN_FLIGHT).contains(&inbound.max_in_flight) {
            return Err(invalid("cache.inbound.max_in_flight", "between 1 and 4096"));
        }
        let s2s = &self.cache.s2s;
        if s2s.max_ttl > MAX_DURATION {
            return Err(invalid("cache.s2s.max_ttl", "at most 24h"));
        }
        if !(1..=MAX_ENTRIES).contains(&s2s.max_entries) {
            return Err(invalid("cache.s2s.max_entries", "between 1 and 100000"));
        }
        if s2s.safety_margin > MAX_DURATION {
            return Err(invalid("cache.s2s.safety_margin", "at most 24h"));
        }
        if s2s.min_backoff.is_zero() || s2s.min_backoff > MAX_DURATION {
            return Err(invalid("cache.s2s.min_backoff", "non-zero, at most 24h"));
        }
        if s2s.max_backoff < s2s.min_backoff || s2s.max_backoff > MAX_DURATION {
            return Err(invalid(
                "cache.s2s.max_backoff",
                "at least cache.s2s.min_backoff, at most 24h",
            ));
        }
        if s2s.acquisition_timeout.is_zero() || s2s.acquisition_timeout > MAX_DURATION {
            return Err(invalid(
                "cache.s2s.acquisition_timeout",
                "non-zero, at most 24h",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "options_tests.rs"]
mod options_tests;
