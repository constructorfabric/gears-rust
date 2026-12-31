//! Configuration for the Postgres cluster plugin (DESIGN.md §7).
//!
//! Two config types exist because the combined cache+lock plugin and the
//! standalone lock-only provider (DESIGN.md §3.5) need different field sets:
//! [`PostgresClusterConfig`] carries the cache-only fields
//! (`cache_reaper_interval_ms`, `lock_reaper_interval_ms`) that
//! [`PostgresLockConfig`] omits. Defaults for the fields both types share are
//! centralized in this module's `default_*` functions so the two types cannot
//! drift (DESIGN.md §7 calls this out explicitly).

use std::fmt;
use std::time::Duration;

use cluster_sdk::ClusterError;
use serde::Deserialize;

/// The masked stand-in rendered for `connection_string` in `Debug` output, so a
/// `{:?}` of a config (in a log line or a panic message) never leaks the DB
/// password the expanded DSN embeds (PGR-M9). The two config types hand-write
/// `Debug` rather than `#[derive]`ing it for this reason.
const REDACTED_DSN: &str = "<redacted>";

/// Default pool size (write pool). DESIGN.md §7.
pub fn default_pool_size() -> u32 {
    5
}

/// Default pool acquire timeout, in milliseconds. DESIGN.md §7.
pub fn default_acquire_timeout() -> u64 {
    5_000
}

/// Default schema for plugin tables. DESIGN.md §7.
pub fn default_schema() -> String {
    "public".to_owned()
}

/// Default TTL reaper interval for `cluster_cache`, in milliseconds. DESIGN.md §7.
pub fn default_reaper_interval() -> u64 {
    10_000
}

/// Default TTL reaper interval for `cluster_lock`, in milliseconds. DESIGN.md §7.
pub fn default_lock_reaper_interval() -> u64 {
    5_000
}

/// Default fence-retention window: one hour, matching the cache-backed
/// defaults' `FENCE_RETENTION_DEFAULT` (DESIGN.md). Orders
/// of magnitude above any plausible lease TTL, and one lapsed row per lock name
/// is cheap.
pub fn default_fence_retention() -> u64 {
    3_600_000
}

/// Default lock-name-cardinality WARN threshold. DESIGN.md §7 / §8 / §11.
pub fn default_lock_name_cardinality_warn_threshold() -> u32 {
    1_000
}

/// Operator hint for replication topology (DESIGN.md §3.6).
///
/// If omitted from config, the plugin detects the effective mode at startup
/// via `SHOW synchronous_standby_names` (empty result → `Async`). `Async` logs
/// `cluster.provider.replication_async` (WARN, once) per ADR-009's safety
/// table but never fails startup — see DESIGN.md §3.6 for the full rationale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplicationMode {
    /// No synchronous standby configured — the common default. Leader-election
    /// and lock claims are not failover-safe under this topology.
    Async,
    /// A synchronous standby is configured. Does not upgrade this plugin's
    /// declared `consistency()`/`*Features` — it only suppresses the WARN
    /// (DESIGN.md §3.6).
    Sync,
}

/// Configuration for the combined `PostgresClusterPlugin` (cache + lock,
/// DESIGN.md §3.2).
#[derive(Clone, Deserialize, toolkit_macros::ExpandVars)]
#[serde(deny_unknown_fields)]
pub struct PostgresClusterConfig {
    /// sqlx connection string. Supports `${VAR}` / `${VAR:-default}` env-var
    /// expansion (e.g. `postgres://user:${DB_PASSWORD}@db:5432/gears`) via
    /// `toolkit_utils::var_expand`, the same mechanism `libs/toolkit-db` uses
    /// for DB passwords/DSNs. The expanded value is inserted as is, so a
    /// password placed in the URL must already be percent-encoded. To pass a
    /// raw password, leave it out of the URL and set `PGPASSWORD`, which sqlx
    /// reads when the URL has none. A credstore-backed (`secret_ref`)
    /// resolution path is deferred to a future iteration (DESIGN.md §12).
    #[expand_vars]
    pub connection_string: String,

    /// Maximum pool size (write pool). Default: 5.
    ///
    /// Sizes the *write pool* only — cache operations, `cluster_lock` row
    /// writes, `pg_notify`, migrations, and the reapers' queries. It does not
    /// bound how many locks this instance can hold: a held lock occupies no
    /// connection between operations, and its acquire/renew/release statements
    /// ride this pool like any other write, briefly (DESIGN.md §3.3). The LISTEN
    /// connections are additional to this number.
    #[serde(default = "default_pool_size")]
    pub pool_max_size: u32,

    /// Pool acquire timeout, in milliseconds. Default: 5000.
    #[serde(default = "default_acquire_timeout")]
    pub pool_acquire_timeout_ms: u64,

    /// Schema for plugin tables. Default: `"public"`.
    #[serde(default = "default_schema")]
    pub schema: String,

    /// TTL reaper interval for `cluster_cache`, in milliseconds. Default: 10000.
    #[serde(default = "default_reaper_interval")]
    pub cache_reaper_interval_ms: u64,

    /// TTL reaper interval for `cluster_lock`, in milliseconds. Default: 5000.
    ///
    /// The **upper** bound on how long the lock reaper sleeps, and the cadence of
    /// its `cluster_postgres_lock_active_names` gauge — an imminent `expires_at`
    /// shortens an individual sleep so an expired lock is reclaimed near its
    /// actual deadline (`lock::reaper`'s "Wake schedule", DESIGN.md §5.2).
    #[serde(default = "default_lock_reaper_interval")]
    pub lock_reaper_interval_ms: u64,

    /// Set to `true` to get an `InvalidConfig` error at startup rather than
    /// silent mis-behaviour if the connection string points to a `PgBouncer` in
    /// transaction mode. Default: `false`.
    #[serde(default)]
    pub pgbouncer_transaction_mode: bool,

    /// Distinct concurrently-held lock-name count past which the lock reaper
    /// logs `cluster.lock.name_cardinality_high` (WARN) and the
    /// `cluster_postgres_lock_active_names` gauge should be alerted on.
    /// Default: 1000 (DESIGN.md §5.1/§8/§11).
    #[serde(default = "default_lock_name_cardinality_warn_threshold")]
    pub lock_name_cardinality_warn_threshold: u32,

    /// How long a `cluster_lock` row outlives the lease it fenced, in
    /// milliseconds. Default: 3600000 (one hour).
    ///
    /// The row's `fence` is what stops a stale holder's `renew`/`release` from
    /// matching a lease someone else now owns, and it is per-`name`: delete the
    /// row and the next acquisition starts again at 1. So the TTL reaper leaves a
    /// lapsed row alone until `expires_at + fence_retention_ms` has passed, and
    /// only the acquire path (which steals a lapsed row in place, at `fence + 1`)
    /// touches it in between (DESIGN.md).
    ///
    /// Set it above the longest lease TTL this deployment takes. Below that, a
    /// holder wedged for longer than the window can return with a token that
    /// matches again.
    ///
    /// **This is the native lock's own window, and it is deliberately not the
    /// cluster gear's `fence_retention` key.** That key governs the *cache-backed
    /// default* backends, whose fence lives in a cache value; this one governs a
    /// fence that lives in a column here. Injecting the gear's key into every
    /// provider's options would make it a silent addition to the plugin config
    /// contract, which each provider's `deny_unknown_fields` would then reject.
    /// The two cannot disagree in a way that matters: a lease name lives in
    /// exactly one backend.
    ///
    /// Zero is rejected at startup. What it costs when raised is one lapsed row
    /// per lock *name* for the length of the window — bounded by name
    /// cardinality, not by acquisition rate.
    #[serde(default = "default_fence_retention")]
    pub fence_retention_ms: u64,

    /// Operator hint for replication topology. If omitted, detected at
    /// startup (DESIGN.md §3.6).
    #[serde(default)]
    pub replication_mode: Option<ReplicationMode>,
}

impl fmt::Debug for PostgresClusterConfig {
    /// Hand-written so `connection_string` (which embeds the DB password after
    /// `expand_vars`) is masked — see [`REDACTED_DSN`] (PGR-M9).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresClusterConfig")
            .field("connection_string", &REDACTED_DSN)
            .field("pool_max_size", &self.pool_max_size)
            .field("pool_acquire_timeout_ms", &self.pool_acquire_timeout_ms)
            .field("schema", &self.schema)
            .field("cache_reaper_interval_ms", &self.cache_reaper_interval_ms)
            .field("lock_reaper_interval_ms", &self.lock_reaper_interval_ms)
            .field(
                "pgbouncer_transaction_mode",
                &self.pgbouncer_transaction_mode,
            )
            .field(
                "lock_name_cardinality_warn_threshold",
                &self.lock_name_cardinality_warn_threshold,
            )
            .field("fence_retention_ms", &self.fence_retention_ms)
            .field("replication_mode", &self.replication_mode)
            .finish()
    }
}

/// Rejects a reaper/poll interval of `0`, which would panic
/// [`tokio::time::interval`] ("delay is zero") the moment the reaper task
/// starts (PGR-E2). `field` names the offending config key in the error.
fn reject_zero_interval(value: u64, field: &str) -> Result<(), ClusterError> {
    if value == 0 {
        return Err(ClusterError::InvalidConfig {
            reason: format!("{field} must be greater than zero"),
        });
    }
    Ok(())
}

/// Rejects a `pool_max_size` of `0`. A zero-sized pool never has a connection
/// to hand out, so every `acquire()` would silently block until
/// `pool_acquire_timeout_ms` elapses instead of failing fast at startup.
fn reject_zero_pool_size(value: u32) -> Result<(), ClusterError> {
    if value == 0 {
        return Err(ClusterError::InvalidConfig {
            reason: "pool_max_size must be greater than zero".to_owned(),
        });
    }
    Ok(())
}

impl PostgresClusterConfig {
    /// Validates config values that can only fail at startup — the schema
    /// identifier (PGR-L4) and the non-zero reaper/poll intervals (PGR-E2) —
    /// before any pool or reaper is constructed. Called at the top of
    /// `build_and_start`.
    ///
    /// # Errors
    /// [`ClusterError::InvalidConfig`] for an unsafe `schema`, a zero
    /// `pool_max_size`, or a zero `cache_reaper_interval_ms` /
    /// `lock_reaper_interval_ms`.
    pub fn validate(&self) -> Result<(), ClusterError> {
        crate::pg_setup::validate_schema(&self.schema)?;
        reject_zero_pool_size(self.pool_max_size)?;
        reject_zero_interval(self.cache_reaper_interval_ms, "cache_reaper_interval_ms")?;
        reject_zero_interval(self.lock_reaper_interval_ms, "lock_reaper_interval_ms")?;
        cluster_sdk::lease::validate_fence_retention(self.fence_retention())?;
        Ok(())
    }

    /// The fence-retention window as a [`Duration`].
    #[must_use]
    pub fn fence_retention(&self) -> Duration {
        Duration::from_millis(self.fence_retention_ms)
    }

    /// The pool acquire timeout as a [`Duration`].
    #[must_use]
    pub fn pool_acquire_timeout(&self) -> Duration {
        Duration::from_millis(self.pool_acquire_timeout_ms)
    }

    /// The cache TTL reaper interval as a [`Duration`].
    #[must_use]
    pub fn cache_reaper_interval(&self) -> Duration {
        Duration::from_millis(self.cache_reaper_interval_ms)
    }

    /// The lock TTL reaper interval as a [`Duration`].
    #[must_use]
    pub fn lock_reaper_interval(&self) -> Duration {
        Duration::from_millis(self.lock_reaper_interval_ms)
    }
}

/// Configuration for the standalone `PostgresLockPlugin` (DESIGN.md §3.5).
///
/// A separate, smaller config type — it only carries the fields the lock
/// primitive actually uses, not the cache-only ones
/// (`cache_reaper_interval_ms`, `lock_reaper_interval_ms`).
#[derive(Clone, Deserialize, toolkit_macros::ExpandVars)]
#[serde(deny_unknown_fields)]
pub struct PostgresLockConfig {
    /// See [`PostgresClusterConfig::connection_string`].
    #[expand_vars]
    pub connection_string: String,

    /// See [`PostgresClusterConfig::pool_max_size`].
    #[serde(default = "default_pool_size")]
    pub pool_max_size: u32,

    /// See [`PostgresClusterConfig::pool_acquire_timeout_ms`].
    #[serde(default = "default_acquire_timeout")]
    pub pool_acquire_timeout_ms: u64,

    /// See [`PostgresClusterConfig::schema`].
    #[serde(default = "default_schema")]
    pub schema: String,

    /// See [`PostgresClusterConfig::lock_reaper_interval_ms`].
    #[serde(default = "default_lock_reaper_interval")]
    pub lock_reaper_interval_ms: u64,

    /// See [`PostgresClusterConfig::pgbouncer_transaction_mode`].
    #[serde(default)]
    pub pgbouncer_transaction_mode: bool,

    /// See [`PostgresClusterConfig::lock_name_cardinality_warn_threshold`].
    #[serde(default = "default_lock_name_cardinality_warn_threshold")]
    pub lock_name_cardinality_warn_threshold: u32,

    /// See [`PostgresClusterConfig::fence_retention_ms`].
    #[serde(default = "default_fence_retention")]
    pub fence_retention_ms: u64,

    /// See [`PostgresClusterConfig::replication_mode`].
    #[serde(default)]
    pub replication_mode: Option<ReplicationMode>,
}

impl fmt::Debug for PostgresLockConfig {
    /// Hand-written so `connection_string` is masked — see [`REDACTED_DSN`]
    /// (PGR-M9).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresLockConfig")
            .field("connection_string", &REDACTED_DSN)
            .field("pool_max_size", &self.pool_max_size)
            .field("pool_acquire_timeout_ms", &self.pool_acquire_timeout_ms)
            .field("schema", &self.schema)
            .field("lock_reaper_interval_ms", &self.lock_reaper_interval_ms)
            .field(
                "pgbouncer_transaction_mode",
                &self.pgbouncer_transaction_mode,
            )
            .field(
                "lock_name_cardinality_warn_threshold",
                &self.lock_name_cardinality_warn_threshold,
            )
            .field("fence_retention_ms", &self.fence_retention_ms)
            .field("replication_mode", &self.replication_mode)
            .finish()
    }
}

impl PostgresLockConfig {
    /// Validates the schema identifier (PGR-L4) and the non-zero lock reaper
    /// interval (PGR-E2) before any pool or reaper is constructed. Called at the
    /// top of `build_and_start`.
    ///
    /// # Errors
    /// [`ClusterError::InvalidConfig`] for an unsafe `schema`, a zero
    /// `pool_max_size`, or a zero `lock_reaper_interval_ms`.
    pub fn validate(&self) -> Result<(), ClusterError> {
        crate::pg_setup::validate_schema(&self.schema)?;
        reject_zero_pool_size(self.pool_max_size)?;
        reject_zero_interval(self.lock_reaper_interval_ms, "lock_reaper_interval_ms")?;
        cluster_sdk::lease::validate_fence_retention(self.fence_retention())?;
        Ok(())
    }

    /// The pool acquire timeout as a [`Duration`].
    #[must_use]
    pub fn pool_acquire_timeout(&self) -> Duration {
        Duration::from_millis(self.pool_acquire_timeout_ms)
    }

    /// The lock TTL reaper interval as a [`Duration`].
    #[must_use]
    pub fn lock_reaper_interval(&self) -> Duration {
        Duration::from_millis(self.lock_reaper_interval_ms)
    }

    /// The fence-retention window as a [`Duration`].
    #[must_use]
    pub fn fence_retention(&self) -> Duration {
        Duration::from_millis(self.fence_retention_ms)
    }
}

// Layer-1 unit tests (TESTING.md §2, config.rs row). Pure serde/expansion — no
// container. `pgbouncer_transaction_mode: true` rejection is builder-level (a
// `build_and_start` concern that needs a pool), covered by the Layer-3 suite,
// not here. Out-of-line (DE1101: an inline test block over 100 lines must live
// in a separate `*_tests.rs` file), mirroring `lock_tests.rs` / `watch_tests.rs`.
#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
