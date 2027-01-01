//! Database configuration types.
//!
//! This gear contains the canonical definitions of all database configuration
//! structures used throughout the system. These types are deserialized directly
//! from Figment configuration.
//!
//! # Configuration Precedence Rules
//!
//! The database configuration system follows a strict precedence hierarchy when
//! merging global server configurations with gear-specific overrides:
//!
//! | Priority | Source | Description | Example |
//! |----------|--------|-------------|---------|
//! | 1 (Highest) | Gear `params` map | Key-value parameters in gear config | `params: {synchronous: "FULL"}` |
//! | 2 | Gear DSN query params | Parameters in gear-level DSN | `sqlite://file.db?synchronous=NORMAL` |
//! | 3 | Gear fields | Individual connection fields | `host: "localhost", port: 5432` |
//! | 4 | Gear DSN base | Core DSN without query params | `postgres://user:pass@host/db` |
//! | 5 | Server `params` map | Key-value parameters in server config | Global server `params` |
//! | 6 | Server DSN query params | Parameters in server-level DSN | Server DSN query string |
//! | 7 | Server fields | Individual connection fields in server | Server `host`, `port`, etc. |
//! | 8 (Lowest) | Server DSN base | Core server DSN without query params | Base server connection string |
//!
//! ## Merge Rules
//!
//! 1. **Field Precedence**: Gear fields always override server fields
//! 2. **DSN Precedence**: Gear DSN overrides server DSN completely
//! 3. **Params Merging**: `params` maps are merged, with gear params taking precedence
//! 4. **Pool Configuration**: Gear pool config overrides server pool config entirely
//! 5. **`SQLite` Paths**: `file`/`path` fields are gear-only and never inherited from servers
//!
//! ## Conflict Detection
//!
//! The system validates configurations and returns [`DbError::ConfigConflict`] for:
//! - `SQLite` DSN with server fields (`host`/`port`)
//! - Non-SQLite DSN with `SQLite` fields (`file`/`path`)
//! - Both `file` and `path` specified for `SQLite`
//! - `SQLite` fields mixed with server connection fields
//!

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;
use toolkit_utils::SecretString;

/// Global database configuration with server-based DBs.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GlobalDatabaseConfig {
    /// Server-based DBs (postgres/mysql/sqlite/etc.), keyed by server name.
    #[serde(default)]
    pub servers: HashMap<String, DbConnConfig>,
    /// Optional dev-only flag to auto-provision DB/schema when missing.
    #[serde(default)]
    pub auto_provision: Option<bool>,
}

/// Reusable DB connection config for both global servers and gears.
/// DSN must be a FULL, valid DSN if provided (dsn crate compliant).
///
/// Not `#[non_exhaustive]`: callers (including first-party tests) build it with struct-literal +
/// `..Default::default()`, so that attribute would break them. Deserialization stays
/// backward-compatible via `#[serde(default)]` on new fields, but adding a public field is a
/// source-breaking change for exhaustive struct-literal callers — see the crate semver note.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct DbConnConfig {
    /// Explicit database engine for this connection.
    ///
    /// This is required for configurations without `dsn`, where the engine cannot be inferred
    /// reliably (e.g. distinguishing `MySQL` vs `PostgreSQL`, or selecting `SQLite` for file/path configs).
    ///
    /// If both `engine` and `dsn` are provided, they must not conflict (validated at runtime).
    #[serde(default)]
    pub engine: Option<DbEngineCfg>,

    // DSN-style (full, valid). Optional: can be absent and rely on fields.
    #[serde(
        default,
        serialize_with = "toolkit_utils::secret_string::serialize_option_exposed"
    )]
    pub dsn: Option<SecretString>,

    // Field-based style; any of these override DSN parts when present:
    pub host: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    #[serde(
        default,
        serialize_with = "toolkit_utils::secret_string::serialize_option_exposed"
    )]
    pub password: Option<SecretString>, // literal password or ${VAR} for env expansion
    pub dbname: Option<String>, // MUST be present in final for server-based DBs
    /// Backend-specific connection parameters.
    ///
    /// Recognized keys are mapped to typed `sqlx` options (`sslmode`,
    /// `application_name`, `statement_cache_capacity`, ...). **Anything else
    /// is a `PostgreSQL` server runtime parameter**, set as if by `SET` on
    /// every session right after it connects. A pooler in session mode (e.g.
    /// `PgBouncer`) keeps it for that session; one in transaction mode does not.
    /// A parameter the server takes only at connection start, such as
    /// `log_disconnections` or `session_preload_libraries`, goes in the
    /// DSN's `options` instead. `client_encoding`, `DateStyle` and `TimeZone`
    /// are ignored: the driver sets them itself and depends on its values.
    ///
    /// That catch-all is how session GUCs are configured, and it is easy to
    /// miss because nothing names them:
    ///
    /// ```yaml
    /// params:
    ///   statement_timeout: "5s"   # abort a single statement that runs longer
    ///   lock_timeout: "2s"        # give up waiting for a row lock
    /// ```
    ///
    /// Neither has a default here, so a deployment that sets nothing has
    /// neither bound. Note that `statement_timeout` bounds one statement, not
    /// a transaction. For the transaction as a whole there is
    /// `transaction_timeout`, added in `PostgreSQL` 17; before that version
    /// there is no equivalent, and `idle_in_transaction_session_timeout`
    /// bounds only the idle part. All three are runtime parameters, so all
    /// three are set the same way.
    ///
    /// `MySQL` has no runtime-parameter equivalent; unrecognized keys there are
    /// rejected rather than forwarded.
    #[serde(default)]
    pub params: Option<HashMap<String, String>>,

    // SQLite file-based helpers (gear-level only; ignored for global):
    pub file: Option<String>,  // relative name under home_dir/gear
    pub path: Option<PathBuf>, // absolute path

    // Connection pool overrides:
    #[serde(default)]
    pub pool: Option<PoolCfg>,

    /// Keepalive ping interval for the dedicated advisory-lock session (PG/MySQL only).
    ///
    /// Defaults to [`crate::advisory_locks::DEFAULT_LOCK_KEEPALIVE`] when unset. Tune below any
    /// proxy/database idle-connection cutoff so the single lock session is not reaped.
    #[serde(with = "toolkit_utils::humantime_serde::option", default)]
    pub lock_keepalive: Option<Duration>,

    // Gear-level only: reference to a global server by name.
    // If absent, this gear config must be fully self-sufficient (dsn or fields).
    pub server: Option<String>,
}

/// Serializable engine selector for configuration.
///
/// Keep this separate from `toolkit_db::DbEngine` (runtime type) to avoid coupling it to serde.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DbEngineCfg {
    Postgres,
    Mysql,
    Sqlite,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PoolCfg {
    pub max_conns: Option<u32>,
    pub min_conns: Option<u32>,
    #[serde(with = "toolkit_utils::humantime_serde::option", default)]
    pub acquire_timeout: Option<Duration>,
    #[serde(with = "toolkit_utils::humantime_serde::option", default)]
    pub idle_timeout: Option<Duration>,
    #[serde(with = "toolkit_utils::humantime_serde::option", default)]
    pub max_lifetime: Option<Duration>,
    pub test_before_acquire: Option<bool>,
}

impl PoolCfg {
    /// Apply pool configuration to `PostgreSQL` pool options.
    #[cfg(feature = "pg")]
    #[must_use]
    pub fn apply_pg(
        &self,
        mut opts: sqlx::postgres::PgPoolOptions,
    ) -> sqlx::postgres::PgPoolOptions {
        if let Some(max_conns) = self.max_conns {
            opts = opts.max_connections(max_conns);
        }
        if let Some(min_conns) = self.min_conns {
            opts = opts.min_connections(min_conns);
        }
        if let Some(acquire_timeout) = self.acquire_timeout {
            opts = opts.acquire_timeout(acquire_timeout);
        }
        if let Some(idle_timeout) = self.idle_timeout {
            opts = opts.idle_timeout(Some(idle_timeout));
        }
        if let Some(max_lifetime) = self.max_lifetime {
            opts = opts.max_lifetime(Some(max_lifetime));
        }
        if let Some(test_before_acquire) = self.test_before_acquire {
            opts = opts.test_before_acquire(test_before_acquire);
        }
        opts
    }

    /// Apply pool configuration to `MySQL` pool options.
    #[cfg(feature = "mysql")]
    #[must_use]
    pub fn apply_mysql(
        &self,
        mut opts: sqlx::mysql::MySqlPoolOptions,
    ) -> sqlx::mysql::MySqlPoolOptions {
        if let Some(max_conns) = self.max_conns {
            opts = opts.max_connections(max_conns);
        }
        if let Some(min_conns) = self.min_conns {
            opts = opts.min_connections(min_conns);
        }
        if let Some(acquire_timeout) = self.acquire_timeout {
            opts = opts.acquire_timeout(acquire_timeout);
        }
        if let Some(idle_timeout) = self.idle_timeout {
            opts = opts.idle_timeout(Some(idle_timeout));
        }
        if let Some(max_lifetime) = self.max_lifetime {
            opts = opts.max_lifetime(Some(max_lifetime));
        }
        if let Some(test_before_acquire) = self.test_before_acquire {
            opts = opts.test_before_acquire(test_before_acquire);
        }
        opts
    }

    /// Apply pool configuration to `SQLite` pool options.
    #[cfg(feature = "sqlite")]
    #[must_use]
    pub fn apply_sqlite(
        &self,
        mut opts: sqlx::sqlite::SqlitePoolOptions,
    ) -> sqlx::sqlite::SqlitePoolOptions {
        if let Some(max_conns) = self.max_conns {
            opts = opts.max_connections(max_conns);
        }
        if let Some(min_conns) = self.min_conns {
            opts = opts.min_connections(min_conns);
        }
        if let Some(acquire_timeout) = self.acquire_timeout {
            opts = opts.acquire_timeout(acquire_timeout);
        }
        if let Some(idle_timeout) = self.idle_timeout {
            opts = opts.idle_timeout(Some(idle_timeout));
        }
        if let Some(max_lifetime) = self.max_lifetime {
            opts = opts.max_lifetime(Some(max_lifetime));
        }
        if let Some(test_before_acquire) = self.test_before_acquire {
            opts = opts.test_before_acquire(test_before_acquire);
        }
        opts
    }
}
