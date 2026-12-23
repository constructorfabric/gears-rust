//! Database connection options and configuration types.

use toolkit_utils::SecretString;
use toolkit_utils::var_expand::expand_env_vars;

use crate::config::{DbConnConfig, DbEngineCfg, GlobalDatabaseConfig, PoolCfg};
use crate::{DbError, DbHandle, Result};

// Pool configuration moved to config.rs

/// Database connection options using typed sqlx `ConnectOptions`.
#[derive(Debug, Clone)]
pub(crate) enum DbConnectOptions {
    /// Connect options for a SQLite database, and how its transactions that may write begin
    /// (`transaction_mode`).
    #[cfg(feature = "sqlite")]
    Sqlite(
        sqlx::sqlite::SqliteConnectOptions,
        crate::sqlite::pragmas::TransactionMode,
    ),
    /// Connect options for a PostgreSQL database, and the server runtime parameters of its
    /// sessions.
    #[cfg(feature = "pg")]
    Postgres(
        sqlx::postgres::PgConnectOptions,
        crate::pg_session::PgSessionSettings,
    ),
    /// Connect options for a MySQL or MariaDB database.
    #[cfg(feature = "mysql")]
    MySql(sqlx::mysql::MySqlConnectOptions),
}

impl std::fmt::Display for DbConnectOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(feature = "sqlite")]
            DbConnectOptions::Sqlite(opts, _) => {
                let filename = opts.get_filename().display().to_string();
                if filename.is_empty() {
                    write!(f, "sqlite://memory")
                } else {
                    write!(f, "sqlite://{filename}")
                }
            }
            #[cfg(feature = "pg")]
            DbConnectOptions::Postgres(opts, _) => {
                write!(
                    f,
                    "postgresql://<redacted>@{}:{}/{}",
                    opts.get_host(),
                    opts.get_port(),
                    opts.get_database().unwrap_or("")
                )
            }
            #[cfg(feature = "mysql")]
            DbConnectOptions::MySql(_opts) => {
                write!(f, "mysql://<redacted>@...")
            }
            #[cfg(not(any(feature = "sqlite", feature = "pg", feature = "mysql")))]
            _ => {
                unreachable!("No database features enabled")
            }
        }
    }
}

#[cfg(feature = "sqlite")]
fn is_memory_filename(path: &std::path::Path) -> bool {
    if path.as_os_str().is_empty() {
        return true;
    }

    match path.to_str() {
        Some(raw) => matches!(
            raw.trim(),
            ":memory:" | "memory:" | "file::memory:" | "file:memory:" | ""
        ),
        None => false,
    }
}

impl DbConnectOptions {
    /// Connect to the database using the configured options.
    ///
    /// `lock_keepalive` sets the ping interval for the dedicated advisory-lock session
    /// (PG/MySQL only; ignored for SQLite/file locks).
    ///
    /// # Errors
    /// Returns an error if the database connection fails.
    pub async fn connect(
        &self,
        pool: PoolCfg,
        lock_keepalive: std::time::Duration,
    ) -> Result<DbHandle> {
        // Referenced here so the parameter is "used" in SQLite-only / no-backend builds where the
        // PG/MySQL arms below are compiled out.
        let _ = lock_keepalive;
        match self {
            #[cfg(feature = "sqlite")]
            DbConnectOptions::Sqlite(opts, transaction_mode) => {
                let mut pool_opts = pool.apply_sqlite(sqlx::sqlite::SqlitePoolOptions::new());

                if is_memory_filename(opts.get_filename()) {
                    // Each connection to `:memory:` is a database of its own: keep exactly one.
                    pool_opts = crate::sqlite::keep_memory_connections(
                        pool_opts.max_connections(1).min_connections(1),
                    );
                    tracing::info!(
                        "Using a single non-expiring connection for in-memory SQLite database"
                    );
                }

                let sqlx_pool = pool_opts.connect_with(opts.clone()).await?;

                let filename = opts.get_filename().display().to_string();
                let dsn = format!("sqlite://{filename}");
                let database_scope = crate::advisory_locks::database_scope_from_dsn(&dsn);
                let locks = crate::advisory_locks::LockManager::file(database_scope);
                let sea = sea_orm::SqlxSqliteConnector::from_sqlx_sqlite_pool(sqlx_pool);

                let handle = DbHandle {
                    engine: crate::DbEngine::Sqlite,
                    dsn,
                    sea,
                    locks,
                    sqlite_begin_immediate: *transaction_mode
                        == crate::sqlite::pragmas::TransactionMode::Immediate,
                };

                Ok(handle)
            }
            #[cfg(feature = "pg")]
            DbConnectOptions::Postgres(opts, settings) => {
                let pool_opts = pool.apply_pg(sqlx::postgres::PgPoolOptions::new());

                let sqlx_pool = settings
                    .connect_pool(pool_opts, opts.clone(), || {})
                    .await?;

                let host = opts.get_host();
                let port = opts.get_port();
                let database = opts.get_database().unwrap_or("");
                let identity = crate::advisory_locks::server_database_identity(
                    "postgres", host, port, database,
                );
                let database_scope = crate::advisory_locks::database_scope_from_identity(&identity);
                let locks = crate::advisory_locks::LockManager::postgres_lazy(
                    opts.clone(),
                    settings.clone(),
                    database_scope,
                    lock_keepalive,
                )?;
                let sea = sea_orm::SqlxPostgresConnector::from_sqlx_postgres_pool(sqlx_pool);

                let handle = DbHandle {
                    engine: crate::DbEngine::Postgres,
                    dsn: format!("postgresql://<redacted>@{host}:{port}/{database}"),
                    sea,
                    locks,
                    sqlite_begin_immediate: false,
                };

                Ok(handle)
            }
            #[cfg(feature = "mysql")]
            DbConnectOptions::MySql(opts) => {
                let pool_opts = pool.apply_mysql(sqlx::mysql::MySqlPoolOptions::new());

                let sqlx_pool = pool_opts.connect_with(opts.clone()).await?;

                let host = opts.get_host();
                let port = opts.get_port();
                let database = opts.get_database().unwrap_or("");
                let identity =
                    crate::advisory_locks::server_database_identity("mysql", host, port, database);
                let database_scope = crate::advisory_locks::database_scope_from_identity(&identity);
                let locks = crate::advisory_locks::LockManager::mysql_lazy(
                    opts.clone(),
                    database_scope,
                    lock_keepalive,
                )?;
                let sea = sea_orm::SqlxMySqlConnector::from_sqlx_mysql_pool(sqlx_pool);

                let handle = DbHandle {
                    engine: crate::DbEngine::MySql,
                    dsn: format!("mysql://<redacted>@{host}:{port}/{database}"),
                    sea,
                    locks,
                    sqlite_begin_immediate: false,
                };

                Ok(handle)
            }
            #[cfg(not(any(feature = "sqlite", feature = "pg", feature = "mysql")))]
            _ => {
                unreachable!("No database features enabled")
            }
        }
    }
}

/// `SQLite` PRAGMA whitelist and validation.
#[cfg(feature = "sqlite")]
pub mod sqlite_pragma {
    use crate::DbError;
    use crate::sqlite::pragmas::TransactionMode;
    use std::collections::HashMap;
    use std::hash::BuildHasher;

    /// Whitelisted `SQLite` PRAGMA parameters.
    const ALLOWED_PRAGMAS: &[&str] = &[
        "wal",
        "synchronous",
        "busy_timeout",
        "journal_mode",
        "transaction_mode",
    ];

    /// Validate and apply `SQLite` PRAGMA parameters to connection options.
    ///
    /// # Errors
    /// Returns `DbError::UnknownSqlitePragma` if an unsupported pragma is provided.
    /// Returns `DbError::InvalidSqlitePragmaValue` if a pragma value is invalid.
    pub fn apply_pragmas<S: BuildHasher>(
        mut opts: sqlx::sqlite::SqliteConnectOptions,
        params: &HashMap<String, String, S>,
    ) -> crate::Result<sqlx::sqlite::SqliteConnectOptions> {
        for (key, value) in params {
            let key_lower = key.to_lowercase();

            if !ALLOWED_PRAGMAS.contains(&key_lower.as_str()) {
                return Err(DbError::UnknownSqlitePragma(key.clone()));
            }

            match key_lower.as_str() {
                "wal" => {
                    let journal_mode = validate_wal_pragma(value)?;
                    opts = opts.pragma("journal_mode", journal_mode);
                }
                "journal_mode" => {
                    let mode = validate_journal_mode_pragma(value)?;
                    opts = opts.pragma("journal_mode", mode);
                }
                "synchronous" => {
                    let sync_mode = validate_synchronous_pragma(value)?;
                    opts = opts.pragma("synchronous", sync_mode);
                }
                "busy_timeout" => {
                    let timeout = validate_busy_timeout_pragma(value)?;
                    opts = opts.pragma("busy_timeout", timeout.to_string());
                }
                // Not a PRAGMA: toolkit-db reads it (`transaction_mode`), the driver never sees it.
                "transaction_mode" => {
                    parse_transaction_mode(value)?;
                }
                _ => unreachable!("Checked against whitelist above"),
            }
        }

        Ok(opts)
    }

    /// How the database's transactions that may write begin: `params`' `transaction_mode`
    /// (any key case), deferred when absent.
    ///
    /// # Errors
    /// Returns `DbError::InvalidSqlitePragma` if the value is neither `deferred` nor `immediate`.
    pub(crate) fn transaction_mode<S: BuildHasher>(
        params: &HashMap<String, String, S>,
    ) -> crate::Result<TransactionMode> {
        params
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("transaction_mode"))
            .map_or(Ok(TransactionMode::default()), |(_, value)| {
                parse_transaction_mode(value)
            })
    }

    /// Parse a `transaction_mode` value.
    fn parse_transaction_mode(value: &str) -> crate::Result<TransactionMode> {
        TransactionMode::parse(value).ok_or_else(|| DbError::InvalidSqlitePragma {
            key: "transaction_mode".to_owned(),
            message: format!("must be deferred/immediate, got '{value}'"),
        })
    }

    /// Validate WAL PRAGMA value.
    fn validate_wal_pragma(value: &str) -> crate::Result<&'static str> {
        match value.to_lowercase().as_str() {
            "true" | "1" => Ok("WAL"),
            "false" | "0" => Ok("DELETE"),
            _ => Err(DbError::InvalidSqlitePragma {
                key: "wal".to_owned(),
                message: format!("must be true/false/1/0, got '{value}'"),
            }),
        }
    }

    /// Validate synchronous PRAGMA value.
    fn validate_synchronous_pragma(value: &str) -> crate::Result<String> {
        match value.to_uppercase().as_str() {
            "OFF" | "NORMAL" | "FULL" | "EXTRA" => Ok(value.to_uppercase()),
            _ => Err(DbError::InvalidSqlitePragma {
                key: "synchronous".to_owned(),
                message: format!("must be OFF/NORMAL/FULL/EXTRA, got '{value}'"),
            }),
        }
    }

    /// Validate `busy_timeout` PRAGMA value.
    fn validate_busy_timeout_pragma(value: &str) -> crate::Result<i64> {
        let timeout = value
            .parse::<i64>()
            .map_err(|_| DbError::InvalidSqlitePragma {
                key: "busy_timeout".to_owned(),
                message: format!("must be a non-negative integer, got '{value}'"),
            })?;

        if timeout < 0 {
            return Err(DbError::InvalidSqlitePragma {
                key: "busy_timeout".to_owned(),
                message: format!("must be non-negative, got '{timeout}'"),
            });
        }

        Ok(timeout)
    }

    /// Validate `journal_mode` PRAGMA value.
    fn validate_journal_mode_pragma(value: &str) -> crate::Result<String> {
        match value.to_uppercase().as_str() {
            "DELETE" | "WAL" | "MEMORY" | "TRUNCATE" | "PERSIST" | "OFF" => {
                Ok(value.to_uppercase())
            }
            _ => Err(DbError::InvalidSqlitePragma {
                key: "journal_mode".to_owned(),
                message: format!("must be DELETE/WAL/MEMORY/TRUNCATE/PERSIST/OFF, got '{value}'"),
            }),
        }
    }
}

/// Build a database handle from configuration (internal).
///
/// This is an internal entry point used by `DbManager` / runtime wiring. Gear code must
/// never observe `DbHandle`; it should use `Db` or `DBProvider<E>` only.
///
/// # Errors
/// Returns an error if the database connection fails or configuration is invalid.
pub(crate) async fn build_db_handle(
    mut cfg: DbConnConfig,
    _global: Option<&GlobalDatabaseConfig>,
) -> Result<DbHandle> {
    // Expand environment variables in DSN and password
    if let Some(dsn) = &cfg.dsn {
        cfg.dsn = Some(SecretString::new(expand_env_vars(dsn.expose())?));
    }
    if let Some(password) = &cfg.password {
        cfg.password = Some(SecretString::new(resolve_password(password.expose())?));
    }

    // Expand environment variables in params
    if let Some(ref mut params) = cfg.params {
        for value in params.values_mut() {
            if value.contains("${") {
                *value = expand_env_vars(value)?;
            }
        }
    }

    // Validate configuration for conflicts
    validate_config_consistency(&cfg)?;

    // Determine database engine and build connection options.
    let engine = determine_engine(&cfg)?;
    let connect_options = match engine {
        DbEngineCfg::Sqlite => build_sqlite_options(&cfg)?,
        DbEngineCfg::Postgres | DbEngineCfg::Mysql => build_server_options(&cfg, engine)?,
    };

    // Build pool configuration
    let pool_cfg = cfg.pool.unwrap_or_default();
    let lock_keepalive = cfg
        .lock_keepalive
        .unwrap_or(crate::advisory_locks::DEFAULT_LOCK_KEEPALIVE);

    // Log connection attempt (without credentials)
    let log_dsn = redact_credentials_in_dsn(cfg.dsn.as_ref().map(SecretString::expose));
    tracing::debug!(dsn = log_dsn, engine = ?engine, "Building database connection");

    // Connect to database
    let handle = connect_options.connect(pool_cfg, lock_keepalive).await?;

    Ok(handle)
}

fn determine_engine(cfg: &DbConnConfig) -> Result<DbEngineCfg> {
    // If both engine and DSN are provided, validate they don't conflict.
    // (We do the same check in validate_config_consistency, but keep this here to ensure
    // determine_engine() never returns a misleading value.)
    if let Some(engine) = cfg.engine {
        if let Some(dsn) = cfg.dsn.as_ref().map(SecretString::expose) {
            let inferred = engine_from_dsn(dsn)?;
            if inferred != engine {
                return Err(DbError::ConfigConflict(format!(
                    "engine='{engine:?}' conflicts with DSN scheme inferred as '{inferred:?}'"
                )));
            }
        }
        return Ok(engine);
    }

    // If DSN is not provided, engine is required.
    //
    // Rationale:
    // - Without DSN we cannot reliably distinguish Postgres vs MySQL.
    // - For SQLite we also want explicit intent (file/path alone is not a transport selector).
    if cfg.dsn.is_none() {
        return Err(DbError::InvalidParameter(
            "Missing 'engine': required when 'dsn' is not provided".to_owned(),
        ));
    }

    // Infer from DSN scheme when present.
    let Some(dsn) = cfg.dsn.as_ref().map(SecretString::expose) else {
        // SAFETY: guarded above by `cfg.dsn.is_none()`.
        return Err(DbError::InvalidParameter(
            "Missing 'dsn': required to infer database engine".to_owned(),
        ));
    };
    engine_from_dsn(dsn)
}

fn engine_from_dsn(dsn: &str) -> Result<DbEngineCfg> {
    let s = dsn.trim_start();
    if s.starts_with("postgres://") || s.starts_with("postgresql://") {
        Ok(DbEngineCfg::Postgres)
    } else if s.starts_with("mysql://") {
        Ok(DbEngineCfg::Mysql)
    } else if s.starts_with("sqlite:") || s.starts_with("sqlite://") {
        Ok(DbEngineCfg::Sqlite)
    } else {
        Err(unknown_dsn(dsn))
    }
}

/// Build `SQLite` connection options from configuration.
#[cfg(feature = "sqlite")]
fn build_sqlite_options(cfg: &DbConnConfig) -> Result<DbConnectOptions> {
    let db_path = if let Some(dsn) = &cfg.dsn {
        parse_sqlite_path_from_dsn(dsn.expose())?
    } else if let Some(path) = &cfg.path {
        path.clone()
    } else if let Some(_file) = &cfg.file {
        // This should not happen as manager.rs should have resolved file to path
        return Err(DbError::InvalidParameter(
            "File path should have been resolved to absolute path".to_owned(),
        ));
    } else {
        return Err(DbError::InvalidParameter(
            "SQLite connection requires either DSN, path, or file".to_owned(),
        ));
    };

    // Ensure parent directory exists
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut opts = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&db_path)
        .create_if_missing(true);

    // Apply PRAGMA parameters with whitelist validation
    if let Some(params) = &cfg.params {
        opts = sqlite_pragma::apply_pragmas(opts, params)?;
    }
    let transaction_mode = cfg
        .params
        .as_ref()
        .map(sqlite_pragma::transaction_mode)
        .transpose()?
        .unwrap_or_default();

    Ok(DbConnectOptions::Sqlite(opts, transaction_mode))
}

#[cfg(not(feature = "sqlite"))]
fn build_sqlite_options(_: &DbConnConfig) -> Result<DbConnectOptions> {
    Err(DbError::FeatureDisabled("SQLite feature not enabled"))
}

/// Apply the connection-level parameters to `opts` and return the rest: the server runtime
/// parameters each session sets for itself.
#[cfg(feature = "pg")]
fn apply_pg_params<S: std::hash::BuildHasher>(
    mut opts: sqlx::postgres::PgConnectOptions,
    params: &std::collections::HashMap<String, String, S>,
) -> Result<(
    sqlx::postgres::PgConnectOptions,
    crate::pg_session::PgSessionSettings,
)> {
    use sqlx::postgres::PgSslMode;

    let mut settings = Vec::new();

    for (key, value) in params {
        let key_lower = key.to_lowercase();
        match key_lower.as_str() {
            // Connection-level SSL parameters
            "sslmode" | "ssl_mode" => {
                let mode = value.parse::<PgSslMode>().map_err(|_| {
                    DbError::InvalidParameter(format!(
                        "Invalid ssl_mode '{value}': expected disable, allow, prefer, require, verify-ca, or verify-full"
                    ))
                })?;
                opts = opts.ssl_mode(mode);
            }
            "sslrootcert" | "ssl_root_cert" => {
                opts = opts.ssl_root_cert(value.as_str());
            }
            "sslcert" | "ssl_client_cert" => {
                opts = opts.ssl_client_cert(value.as_str());
            }
            "sslkey" | "ssl_client_key" => {
                opts = opts.ssl_client_key(value.as_str());
            }
            // Other connection-level parameters
            "application_name" => {
                opts = opts.application_name(value);
            }
            "statement_cache_capacity" => {
                let capacity = value.parse::<usize>().map_err(|_| {
                    DbError::InvalidParameter(format!(
                        "Invalid statement_cache_capacity '{value}': expected positive integer"
                    ))
                })?;
                opts = opts.statement_cache_capacity(capacity);
            }
            "extra_float_digits" => {
                let val = value.parse::<i8>().map_err(|_| {
                    DbError::InvalidParameter(format!(
                        "Invalid extra_float_digits '{value}': expected integer between -15 and 3"
                    ))
                })?;
                if !(-15..=3).contains(&val) {
                    return Err(DbError::InvalidParameter(format!(
                        "Invalid extra_float_digits '{value}': expected integer between -15 and 3"
                    )));
                }
                // `sqlx` sends this one at login too, where a pooler refuses or drops it.
                opts = opts.extra_float_digits(None);
                settings.push((key_lower, val.to_string()));
            }
            // `sqlx` sends its own values at login and reads the server's answers by them.
            "client_encoding" | "datestyle" | "timezone" => {
                tracing::warn!(
                    param = %key,
                    "ignoring a session parameter that the PostgreSQL driver sets itself"
                );
            }
            // The server accepts these after the login too, but loads the libraries only at it.
            "session_preload_libraries" | "local_preload_libraries" => {
                return Err(DbError::InvalidParameter(format!(
                    "'{key}' takes effect only at connection start: set it in the DSN's 'options'"
                )));
            }
            _ => settings.push((key.clone(), value.clone())),
        }
    }

    Ok((opts, settings.into_iter().collect()))
}

/// Apply `MySQL`-specific parameters. `MySQL` has no runtime options like `PostgreSQL`,
/// so all params are connection-level settings.
#[cfg(feature = "mysql")]
fn apply_mysql_params<S: std::hash::BuildHasher>(
    mut opts: sqlx::mysql::MySqlConnectOptions,
    params: &std::collections::HashMap<String, String, S>,
) -> Result<sqlx::mysql::MySqlConnectOptions> {
    use sqlx::mysql::MySqlSslMode;

    for (key, value) in params {
        let key_lower = key.to_lowercase();
        match key_lower.as_str() {
            // SSL parameters
            "sslmode" | "ssl_mode" | "ssl-mode" => {
                let mode = value.parse::<MySqlSslMode>().map_err(|_| {
                    DbError::InvalidParameter(format!(
                        "Invalid ssl_mode '{value}': expected disabled, preferred, required, verify_ca, or verify_identity"
                    ))
                })?;
                opts = opts.ssl_mode(mode);
            }
            "sslca" | "ssl_ca" | "ssl-ca" => {
                opts = opts.ssl_ca(value.as_str());
            }
            "sslcert" | "ssl_client_cert" | "ssl-cert" => {
                opts = opts.ssl_client_cert(value.as_str());
            }
            "sslkey" | "ssl_client_key" | "ssl-key" => {
                opts = opts.ssl_client_key(value.as_str());
            }
            // Connection parameters
            "charset" => {
                opts = opts.charset(value);
            }
            "collation" => {
                opts = opts.collation(value);
            }
            "statement_cache_capacity" => {
                let capacity = value.parse::<usize>().map_err(|_| {
                    DbError::InvalidParameter(format!(
                        "Invalid statement_cache_capacity '{value}': expected positive integer"
                    ))
                })?;
                opts = opts.statement_cache_capacity(capacity);
            }
            "connect_timeout" | "connect-timeout" => {
                // NOTE: `sqlx::mysql::MySqlConnectOptions` does not expose a typed connect-timeout
                // setter. We still accept and validate this parameter for compatibility with
                // DSN-style configuration and integration tests, but it currently does not
                // change runtime behavior.
                let _secs = value.parse::<u64>().map_err(|_| {
                    DbError::InvalidParameter(format!(
                        "Invalid connect_timeout '{value}': expected non-negative integer seconds"
                    ))
                })?;
            }
            "socket" => {
                opts = opts.socket(value.as_str());
            }
            "timezone" => {
                let tz = if value.eq_ignore_ascii_case("none") || value.is_empty() {
                    None
                } else {
                    Some(value.clone())
                };
                opts = opts.timezone(tz);
            }
            "pipes_as_concat" => {
                let flag = parse_bool_param("pipes_as_concat", value)?;
                opts = opts.pipes_as_concat(flag);
            }
            "no_engine_substitution" => {
                let flag = parse_bool_param("no_engine_substitution", value)?;
                opts = opts.no_engine_substitution(flag);
            }
            "enable_cleartext_plugin" => {
                let flag = parse_bool_param("enable_cleartext_plugin", value)?;
                opts = opts.enable_cleartext_plugin(flag);
            }
            "set_names" => {
                let flag = parse_bool_param("set_names", value)?;
                opts = opts.set_names(flag);
            }
            // Unknown parameters - MySQL doesn't support arbitrary runtime params
            _ => {
                return Err(DbError::InvalidParameter(format!(
                    "Unknown MySQL connection parameter: '{key}'"
                )));
            }
        }
    }

    Ok(opts)
}

/// Parse a boolean parameter value.
#[cfg(feature = "mysql")]
fn parse_bool_param(name: &str, value: &str) -> Result<bool> {
    match value.to_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(DbError::InvalidParameter(format!(
            "Invalid {name} '{value}': expected true/false/1/0/yes/no/on/off"
        ))),
    }
}

/// Build server-based connection options from configuration.
fn build_server_options(cfg: &DbConnConfig, engine: DbEngineCfg) -> Result<DbConnectOptions> {
    // When neither `pg` nor `mysql` features are enabled, the match arms that would use `cfg`
    // are compiled out, but the function still needs to compile cleanly under `-D warnings`.
    #[cfg(not(any(feature = "pg", feature = "mysql")))]
    let _ = cfg;

    match engine {
        DbEngineCfg::Postgres => {
            #[cfg(feature = "pg")]
            {
                let mut opts = if let Some(dsn) = &cfg.dsn {
                    dsn.expose()
                        .parse::<sqlx::postgres::PgConnectOptions>()
                        .map_err(|e| DbError::InvalidParameter(e.to_string()))?
                } else {
                    sqlx::postgres::PgConnectOptions::new()
                };

                // Override with individual fields
                if let Some(host) = &cfg.host {
                    opts = opts.host(host);
                }
                if let Some(port) = cfg.port {
                    opts = opts.port(port);
                }
                if let Some(user) = &cfg.user {
                    opts = opts.username(user);
                }
                if let Some(password) = &cfg.password {
                    opts = opts.password(password.expose());
                }
                if let Some(dbname) = &cfg.dbname {
                    opts = opts.database(dbname);
                } else if cfg.dsn.is_none() {
                    return Err(DbError::InvalidParameter(
                        "dbname is required for PostgreSQL connections".to_owned(),
                    ));
                }

                // Apply additional parameters
                let mut settings = crate::pg_session::PgSessionSettings::default();
                if let Some(params) = &cfg.params {
                    (opts, settings) = apply_pg_params(opts, params)?;
                }

                Ok(DbConnectOptions::Postgres(opts, settings))
            }
            #[cfg(not(feature = "pg"))]
            {
                Err(DbError::FeatureDisabled("PostgreSQL feature not enabled"))
            }
        }
        DbEngineCfg::Mysql => {
            #[cfg(feature = "mysql")]
            {
                let mut opts = if let Some(dsn) = &cfg.dsn {
                    dsn.expose()
                        .parse::<sqlx::mysql::MySqlConnectOptions>()
                        .map_err(|e| DbError::InvalidParameter(e.to_string()))?
                } else {
                    sqlx::mysql::MySqlConnectOptions::new()
                };

                // Override with individual fields
                if let Some(host) = &cfg.host {
                    opts = opts.host(host);
                }
                if let Some(port) = cfg.port {
                    opts = opts.port(port);
                }
                if let Some(user) = &cfg.user {
                    opts = opts.username(user);
                }
                if let Some(password) = &cfg.password {
                    opts = opts.password(password.expose());
                }
                if let Some(dbname) = &cfg.dbname {
                    opts = opts.database(dbname);
                } else if cfg.dsn.is_none() {
                    return Err(DbError::InvalidParameter(
                        "dbname is required for MySQL connections".to_owned(),
                    ));
                }

                // Apply additional parameters
                if let Some(params) = &cfg.params {
                    opts = apply_mysql_params(opts, params)?;
                }

                Ok(DbConnectOptions::MySql(opts))
            }
            #[cfg(not(feature = "mysql"))]
            {
                Err(DbError::FeatureDisabled("MySQL feature not enabled"))
            }
        }
        DbEngineCfg::Sqlite => Err(DbError::InvalidParameter(
            "build_server_options called with sqlite engine".to_owned(),
        )),
    }
}

/// Parse `SQLite` path from DSN.
#[cfg(feature = "sqlite")]
fn parse_sqlite_path_from_dsn(dsn: &str) -> Result<std::path::PathBuf> {
    if dsn.starts_with("sqlite:") {
        let path_part = dsn
            .strip_prefix("sqlite:")
            .ok_or_else(|| DbError::InvalidParameter("Invalid SQLite DSN".to_owned()))?;
        let path_part = if path_part.starts_with("//") {
            path_part
                .strip_prefix("//")
                .ok_or_else(|| DbError::InvalidParameter("Invalid SQLite DSN".to_owned()))?
        } else {
            path_part
        };

        // Remove query parameters
        let path_part = if let Some(pos) = path_part.find('?') {
            &path_part[..pos]
        } else {
            path_part
        };

        Ok(std::path::PathBuf::from(path_part))
    } else {
        Err(DbError::InvalidParameter(
            "Invalid SQLite DSN: expected it to start with 'sqlite:'".to_owned(),
        ))
    }
}

/// Resolve password from environment variable if it starts with ${VAR}.
///
/// The name is whatever sits between the braces, handed to `std::env::var`
/// as it is: the process environment is the authority on what a variable
/// name can be, and a shell's identifier rule is narrower than it (a name
/// like `DB-PASSWORD` is set by a container runtime and read by this
/// function without complaint). When the lookup fails the name is printed
/// in `DbError::EnvVar`, escaped by the error's own rendering, so a newline
/// in it cannot split the log line -- the escaping sits on the type, and
/// reaches every caller that builds the variant.
fn resolve_password(password: &str) -> Result<String> {
    if password.starts_with("${") && password.ends_with('}') {
        let var_name = &password[2..password.len() - 1];
        std::env::var(var_name).map_err(|source| DbError::EnvVar {
            name: var_name.to_owned(),
            source,
        })
    } else {
        Ok(password.to_owned())
    }
}

/// Validate configuration for consistency and detect conflicts.
fn validate_config_consistency(cfg: &DbConnConfig) -> Result<()> {
    // Validate engine against DSN if both are present
    if let (Some(engine), Some(dsn)) = (cfg.engine, cfg.dsn.as_ref().map(SecretString::expose)) {
        let inferred = engine_from_dsn(dsn)?;
        if inferred != engine {
            return Err(DbError::ConfigConflict(format!(
                "engine='{engine:?}' conflicts with DSN scheme inferred as '{inferred:?}'"
            )));
        }
    }

    // Check for SQLite vs server engine conflicts
    if let Some(dsn) = &cfg.dsn {
        let is_sqlite_dsn = dsn.expose().starts_with("sqlite");
        let has_sqlite_fields = cfg.file.is_some() || cfg.path.is_some();
        let has_server_fields = cfg.host.is_some() || cfg.port.is_some();

        if is_sqlite_dsn && has_server_fields {
            return Err(DbError::ConfigConflict(
                "SQLite DSN cannot be used with host/port fields".to_owned(),
            ));
        }

        if !is_sqlite_dsn && has_sqlite_fields {
            return Err(DbError::ConfigConflict(
                "Non-SQLite DSN cannot be used with file/path fields".to_owned(),
            ));
        }

        // Check for server vs non-server DSN conflicts
        if !is_sqlite_dsn
            && cfg.server.is_some()
            && (cfg.host.is_some()
                || cfg.port.is_some()
                || cfg.user.is_some()
                || cfg.password.is_some()
                || cfg.dbname.is_some())
        {
            // This is actually allowed - server provides base config, DSN can override
            // Fields here override DSN parts intentionally.
        }
    }

    // Check for SQLite-specific conflicts
    if cfg.file.is_some() && cfg.path.is_some() {
        return Err(DbError::ConfigConflict(
            "Cannot specify both 'file' and 'path' for SQLite - use one or the other".to_owned(),
        ));
    }

    if (cfg.file.is_some() || cfg.path.is_some()) && (cfg.host.is_some() || cfg.port.is_some()) {
        return Err(DbError::ConfigConflict(
            "SQLite file/path fields cannot be used with host/port fields".to_owned(),
        ));
    }

    // If engine explicitly says SQLite, reject server connection fields early (even without DSN)
    if cfg.engine == Some(DbEngineCfg::Sqlite)
        && (cfg.host.is_some()
            || cfg.port.is_some()
            || cfg.user.is_some()
            || cfg.password.is_some()
            || cfg.dbname.is_some())
    {
        return Err(DbError::ConfigConflict(
            "engine=sqlite cannot be used with host/port/user/password/dbname fields".to_owned(),
        ));
    }

    // If engine explicitly says server-based, reject sqlite file/path early (even without DSN)
    if matches!(cfg.engine, Some(DbEngineCfg::Postgres | DbEngineCfg::Mysql))
        && (cfg.file.is_some() || cfg.path.is_some())
    {
        return Err(DbError::ConfigConflict(
            "engine=postgres/mysql cannot be used with file/path fields".to_owned(),
        ));
    }

    Ok(())
}

/// Redact credentials from DSN for logging.
///
/// Always safe to print: the password in the userinfo part and every query
/// value that is not known to be harmless are masked, and a DSN whose
/// credentials cannot be located reliably becomes `***` as a whole.
#[must_use]
pub fn redact_credentials_in_dsn(dsn: Option<&str>) -> String {
    dsn.map_or_else(|| "none".to_owned(), |dsn| redact_dsn(dsn, "***"))
}

/// Same as [`redact_credentials_in_dsn`], with the more visible
/// `***REDACTED***` mask of the effective-config dump.
#[must_use]
pub fn redact_dsn_for_dump(dsn: &str) -> String {
    redact_dsn(dsn, "***REDACTED***")
}

fn redact_dsn(dsn: &str, mask: &str) -> String {
    redact_dsn_parts(dsn, mask).unwrap_or_else(|| mask.to_owned())
}

/// `None` when the DSN is malformed in a way that leaves no reliable way to tell
/// where a credential is: an unescaped '/', '?' or '#' in a password moves the
/// rest of it into the path, the query or the fragment.
fn redact_dsn_parts(dsn: &str, mask: &str) -> Option<String> {
    let (base, query) = match dsn.split_once('?') {
        Some((base, query)) => (base, Some(query)),
        None => (dsn, None),
    };
    // A raw '@' in the query may end a userinfo password that contains '?'. No
    // parameter name or base tells the two apart: "app:p@1?user=pw@db" has both
    // a userinfo part and a known parameter. A literal '@' is written as "%40".
    if query.is_some_and(|query| query.contains('@')) {
        return None;
    }

    let base = if let Some(path) = base.trim_start().strip_prefix("sqlite:") {
        if sqlite_path_has_userinfo(path) {
            return None;
        }
        base.to_owned()
    } else {
        redact_server_base(base, mask).filter(|_| !dsn.contains('#'))?
    };

    Some(match query {
        Some(query) => format!("{base}?{}", redact_query(query, mask)),
        None => base,
    })
}

/// Whether what follows `sqlite:` looks like `user:pw@host` rather than a path.
/// A path may hold '@', but not after a ':' other than the one of a drive letter.
fn sqlite_path_has_userinfo(path: &str) -> bool {
    let path = path.trim_start_matches('/');
    let path = path.strip_prefix("file:").unwrap_or(path);
    let path = path.trim_start_matches('/');
    let path = match path.as_bytes() {
        [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic() => &path[2..],
        _ => path,
    };
    path.rsplit_once('@')
        .is_some_and(|(before, _)| before.contains(':'))
}

/// Mask the password of a server DSN without its query.
fn redact_server_base(base: &str, mask: &str) -> Option<String> {
    let mut parsed = url::Url::parse(base).ok()?;
    // "app:pw@host" parses as the scheme "app" with an opaque path.
    if parsed.cannot_be_a_base() || !base.contains("://") || parsed.path().contains('@') {
        return None;
    }
    if parsed.password().is_none() {
        return Some(base.to_owned());
    }
    parsed.set_password(Some(mask)).ok()?;
    Some(parsed.to_string())
}

/// Mask every query value that is not known to be harmless.
///
/// An unescaped '&' splits a password into further pieces, so after the first
/// masked value a piece that is not a known parameter is masked as a whole.
fn redact_query(query: &str, mask: &str) -> String {
    let mut masked_one = false;
    let mut pieces = Vec::new();
    for piece in query.split('&') {
        pieces.push(match piece.split_once('=') {
            Some((key, _)) if SAFE_DSN_PARAMS.contains(&key.to_ascii_lowercase().as_str()) => {
                piece.to_owned()
            }
            Some((key, _)) if !masked_one => {
                masked_one = true;
                format!("{key}={mask}")
            }
            _ => {
                masked_one = true;
                mask.to_owned()
            }
        });
    }
    pieces.join("&")
}

/// Query parameters that are printed as they are. An allow-list, so that a new
/// or misspelled parameter is masked rather than leaked.
const SAFE_DSN_PARAMS: &[&str] = &[
    // Postgres and MySQL
    "application_name",
    "channel_binding",
    "charset",
    "collation",
    "connect_timeout",
    "dbname",
    "host",
    "hostaddr",
    "keepalives",
    "keepalives_count",
    "keepalives_idle",
    "keepalives_interval",
    "options",
    "port",
    "socket",
    "ssl-ca",
    "ssl-cert",
    "ssl-key",
    "ssl-mode",
    "ssl-root-cert",
    "sslca",
    "sslcert",
    "sslkey",
    "sslmode",
    "sslnegotiation",
    "sslrootcert",
    "statement-cache-capacity",
    "target_session_attrs",
    "time-zone",
    "timezone",
    "tls-sni-servername",
    "user",
    // SQLite
    "auto_vacuum",
    "busy_timeout",
    "cache",
    "foreign_keys",
    "immutable",
    "journal_mode",
    "locking_mode",
    "mode",
    "synchronous",
    "transaction_mode",
    "vfs",
    "wal",
];

/// The error for a DSN of an unsupported scheme. It names the scheme only: the
/// rest of the DSN may hold a password.
pub(crate) fn unknown_dsn(dsn: &str) -> DbError {
    let scheme = dsn
        .trim_start()
        .split_once("://")
        .map(|(scheme, _)| scheme)
        .filter(|scheme| {
            !scheme.is_empty()
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        });
    DbError::UnknownDsn(scheme.map_or_else(
        || "missing or malformed scheme".to_owned(),
        |scheme| format!("unsupported scheme '{scheme}'"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pooler such as `PgBouncer` refuses a connection whose startup options it does not know,
    /// so only those the DSN itself asks for may be sent.
    #[cfg(feature = "pg")]
    #[test]
    fn a_runtime_parameter_is_not_sent_as_a_postgres_startup_option() {
        let params = std::collections::HashMap::from([
            ("lock_timeout".to_owned(), "7s".to_owned()),
            ("extra_float_digits".to_owned(), "0".to_owned()),
        ]);
        let startup_options = |dsn: &str| {
            let (opts, _) = apply_pg_params(dsn.parse().unwrap(), &params).unwrap();
            assert!(format!("{opts:?}").contains("extra_float_digits: None"));
            opts.get_options().map(str::to_owned)
        };

        assert_eq!(startup_options("postgres://u@db/app"), None);
        assert_eq!(
            startup_options("postgres://u@db/app?options=-c%20geqo%3Doff").as_deref(),
            Some("-c geqo=off")
        );
    }

    #[cfg(feature = "pg")]
    #[test]
    fn a_preload_library_is_refused_as_a_session_parameter() {
        for name in ["session_preload_libraries", "local_preload_libraries"] {
            let params =
                std::collections::HashMap::from([(name.to_owned(), "auto_explain".to_owned())]);
            let error = apply_pg_params("postgres://u@db/app".parse().unwrap(), &params)
                .unwrap_err()
                .to_string();
            assert!(error.contains(name), "{error}");
        }
    }

    /// `transaction_mode` is a toolkit-db parameter: validated with the pragmas, never handed to
    /// the driver, and parsed (any case) into the mode the database's writers begin with.
    #[cfg(feature = "sqlite")]
    #[test]
    fn transaction_mode_is_validated_and_read_by_toolkit_db() {
        use crate::sqlite::pragmas::TransactionMode;
        let params = |value: &str| {
            std::collections::HashMap::from([("transaction_mode".to_owned(), value.to_owned())])
        };
        let opts = sqlx::sqlite::SqliteConnectOptions::new();
        for value in ["immediate", "Deferred"] {
            assert!(sqlite_pragma::apply_pragmas(opts.clone(), &params(value)).is_ok());
        }
        assert_eq!(
            sqlite_pragma::transaction_mode(&params("IMMEDIATE")).unwrap(),
            TransactionMode::Immediate
        );
        assert_eq!(
            sqlite_pragma::transaction_mode(&params("deferred")).unwrap(),
            TransactionMode::Deferred
        );
        assert_eq!(
            sqlite_pragma::transaction_mode(&std::collections::HashMap::<String, String>::new())
                .unwrap(),
            TransactionMode::Deferred
        );
        assert!(matches!(
            sqlite_pragma::apply_pragmas(opts, &params("exclusive")),
            Err(DbError::InvalidSqlitePragma { key, .. }) if key == "transaction_mode"
        ));
    }

    /// A well-formed placeholder resolves to the variable's value, and an
    /// unset one is `DbError::EnvVar` naming the variable. The value and
    /// the names are generated rather than written as literals: nothing
    /// depends on what they are, and a string literal handed to something
    /// named `password` is, to `CodeQL`'s hard-coded-credential rule, a
    /// credential committed to the repository (the redis-cluster-plugin
    /// tests generate their throwaway ACL password for the same reason).
    #[test]
    fn a_placeholder_resolves_to_its_variable_or_names_it() {
        let value = uuid::Uuid::new_v4().simple().to_string();
        let name = format!("TOOLKIT_DB_TEST_{}", uuid::Uuid::new_v4().simple());
        temp_env::with_var(&name, Some(&value), || {
            assert_eq!(
                resolve_password(&format!("${{{name}}}")).expect("a set variable resolves"),
                value
            );
        });
        temp_env::with_var_unset(&name, || {
            let error = resolve_password(&format!("${{{name}}}"))
                .expect_err("an unset variable is an error, not an empty password");
            assert!(
                matches!(&error, DbError::EnvVar { name: named, .. } if *named == name),
                "the error names the variable: {error}"
            );
            assert!(
                error.to_string().contains(&name),
                "and so does its message: {error}"
            );
        });
        assert_eq!(
            resolve_password(&value).expect("a value that is not a placeholder passes through"),
            value
        );
    }

    /// The environment, not a shell, decides what a name is: a name a
    /// container runtime sets and a POSIX shell could not export resolves
    /// like any other.
    #[test]
    fn a_name_that_is_not_a_shell_identifier_resolves_too() {
        let value = uuid::Uuid::new_v4().simple().to_string();
        let name = format!("TOOLKIT-DB-TEST-{}", uuid::Uuid::new_v4().simple());
        temp_env::with_var(&name, Some(&value), || {
            assert_eq!(
                resolve_password(&format!("${{{name}}}")).expect("the environment holds it"),
                value
            );
        });
    }

    /// The name is printed when the lookup fails, and it comes from
    /// configuration: a newline in it used to split the log line in two,
    /// with the second half sitting where a reader expects a record. The
    /// error's rendering escapes it, on the type, for every caller.
    #[test]
    fn a_newline_in_the_name_does_not_split_the_error_line() {
        let generated = uuid::Uuid::new_v4().simple().to_string();
        let name = format!("TOOLKIT_DB_TEST_{generated}\nERROR forged line");
        let error = temp_env::with_var_unset(&name, || {
            resolve_password(&format!("${{{name}}}"))
                .expect_err("a variable with a newline in its name is not set")
        });
        let text = error.to_string();
        assert!(!text.contains('\n'), "one line: {text:?}");
        assert!(
            text.contains("\\nERROR forged line"),
            "escaped, not dropped: {text}"
        );
    }

    #[test]
    fn determine_engine_requires_engine_when_dsn_missing() {
        let cfg = DbConnConfig {
            dsn: None,
            engine: None,
            ..Default::default()
        };

        let err = determine_engine(&cfg).unwrap_err();
        assert!(matches!(err, DbError::InvalidParameter(_)));
        assert!(err.to_string().contains("Missing 'engine'"));
    }

    #[test]
    fn determine_engine_infers_from_dsn_when_engine_missing() {
        let cfg = DbConnConfig {
            engine: None,
            dsn: Some(SecretString::new("sqlite::memory:")),
            ..Default::default()
        };

        let engine = determine_engine(&cfg).unwrap();
        assert_eq!(engine, DbEngineCfg::Sqlite);
    }

    #[test]
    fn engine_and_dsn_match_ok() {
        let cases = [
            (DbEngineCfg::Postgres, "postgres://user:pass@localhost/db"),
            (DbEngineCfg::Postgres, "postgresql://user:pass@localhost/db"),
            (DbEngineCfg::Mysql, "mysql://user:pass@localhost/db"),
            (DbEngineCfg::Sqlite, "sqlite::memory:"),
            (DbEngineCfg::Sqlite, "sqlite:///tmp/test.db"),
        ];

        for (engine, dsn) in cases {
            let cfg = DbConnConfig {
                engine: Some(engine),
                dsn: Some(SecretString::new(dsn)),
                ..Default::default()
            };
            validate_config_consistency(&cfg).unwrap();
            assert_eq!(determine_engine(&cfg).unwrap(), engine);
        }
    }

    #[test]
    fn engine_and_dsn_mismatch_is_error() {
        let cases = [
            (DbEngineCfg::Postgres, "mysql://user:pass@localhost/db"),
            (DbEngineCfg::Mysql, "postgres://user:pass@localhost/db"),
            (DbEngineCfg::Sqlite, "postgresql://user:pass@localhost/db"),
        ];

        for (engine, dsn) in cases {
            let cfg = DbConnConfig {
                engine: Some(engine),
                dsn: Some(SecretString::new(dsn)),
                ..Default::default()
            };

            let err = validate_config_consistency(&cfg).unwrap_err();
            assert!(matches!(err, DbError::ConfigConflict(_)));
        }
    }

    #[test]
    fn unknown_dsn_is_error() {
        let cfg = DbConnConfig {
            engine: None,
            dsn: Some(SecretString::new("unknown://localhost/db")),
            ..Default::default()
        };

        // Consistency validation doesn't validate unknown schemes unless `engine` is set,
        // but engine determination must fail.
        validate_config_consistency(&cfg).unwrap();
        let err = determine_engine(&cfg).unwrap_err();
        assert!(matches!(err, DbError::UnknownDsn(_)));
        assert_eq!(err.to_string(), "Unknown DSN: unsupported scheme 'unknown'");
    }

    #[test]
    fn unknown_dsn_error_has_no_credentials() {
        for dsn in [
            // The single slash of https://github.com/constructorfabric/gears-rust/issues/4929
            "postgres:/app:S3CRET@db/app",
            "Postgres://app:S3CRET@db:5432/app",
            "app:S3CRET@db:5432/app",
            "app:S3CRET://x@db/app",
            "host=db password=S3CRET",
        ] {
            let err = engine_from_dsn(dsn).unwrap_err();
            assert!(!format!("{err} {err:?}").contains("S3CRET"), "{err:?}");
            let err = crate::DbHandle::detect(dsn).unwrap_err();
            assert!(!format!("{err} {err:?}").contains("S3CRET"), "{err:?}");
        }
    }

    #[test]
    fn redaction_masks_query_passwords_and_keeps_the_rest() {
        for (dsn, expected) in [
            (
                "postgres://db:5432/app?user=app&password=S3CRET&sslmode=require",
                "postgres://db:5432/app?user=app&password=***&sslmode=require",
            ),
            (
                "postgres://app@db/app?pass%77ord=S3CRET",
                "postgres://app@db/app?pass%77ord=***",
            ),
            (
                "postgres://app:S3CRET@db/app?PASSWORD=S3CRET",
                "postgres://app:***@db/app?PASSWORD=***",
            ),
            (
                "postgres://db/app?password=S3&CRET&sslmode=require",
                "postgres://db/app?password=***&***&sslmode=require",
            ),
            (
                "postgres://db/app?user=app%40srv&pass=S3CRET",
                "postgres://db/app?user=app%40srv&pass=***",
            ),
            (
                "postgres://db/app?options=-c%20search_path%3Dbss,public\
                 &target_session_attrs=read-write&channel_binding=require\
                 &sslnegotiation=direct&keepalives=1&keepalives_idle=30&password=S3CRET",
                "postgres://db/app?options=-c%20search_path%3Dbss,public\
                 &target_session_attrs=read-write&channel_binding=require\
                 &sslnegotiation=direct&keepalives=1&keepalives_idle=30&password=***",
            ),
            (
                "sqlite:///data/a@b.db?mode=rwc&key=S3CRET",
                "sqlite:///data/a@b.db?mode=rwc&key=***",
            ),
            ("sqlite://C:/data/a@b.db", "sqlite://C:/data/a@b.db"),
            ("sqlite:C:\\data\\a@b.db", "sqlite:C:\\data\\a@b.db"),
            ("sqlite:file:data/a@b.db", "sqlite:file:data/a@b.db"),
            ("sqlite://:memory:", "sqlite://:memory:"),
        ] {
            assert_eq!(redact_credentials_in_dsn(Some(dsn)), expected);
        }
    }

    #[test]
    fn redaction_hides_a_dsn_it_cannot_take_apart() {
        for dsn in [
            "app:S3CRET@db:5432/app",
            "postgres://app:S3C/RET@db/app",
            "postgres://app:12#S3CRET@db/app",
            "postgres://app:12?S3CRET@db/app",
            "postgres://app:12/S3CRET@db/app",
            "postgres://app:p@1?S3CRET@db/app",
            "postgres://app:p@1/S3CRET@db/app",
            "postgres://app:p@1#S3CRET@db/app",
            "postgres://app@db/app#password=S3CRET",
            "postgres://app:1?user=S3CRET@db/app",
            "postgres://app:p@1?user=S3CRET@db/app",
            "postgres://app:p@1?application_name=S3CRET@db/app",
            "postgres:/app:S3CRET@db/app",
            "sqlite://app:S3CRET@db/app",
            "sqlite:app:S3CRET@db/app",
            "sqlite:/app:S3CRET@db/app",
            "sqlite://app:12/S3CRET@db/app",
            "host=db password=S3CRET",
        ] {
            assert_eq!(redact_credentials_in_dsn(Some(dsn)), "***", "{dsn}");
        }
    }

    proptest::proptest! {
        /// Whatever unescaped characters a password has, its end never survives.
        #[test]
        fn redaction_never_prints_the_password(
            prefix in "([@/?#:&=+;%1x]|[?&](user|host|application_name|options)=){0,6}",
            query_prefix in "[@/?#:&=+;%1x]{0,6}",
        ) {
            for dsn in [
                format!("postgres://app:{prefix}S3CRET@db:5432/app"),
                format!("mysql://app:{prefix}S3CRET@db/app?ssl-mode=REQUIRED"),
                format!("postgres://db/app?user=app&password={query_prefix}S3CRET"),
                format!("postgres://app@db/app?password={query_prefix}S3CRET&sslmode=require"),
            ] {
                let redacted = redact_credentials_in_dsn(Some(&dsn));
                proptest::prop_assert!(!redacted.contains("S3CRET"), "{} -> {}", dsn, redacted);
            }
        }
    }
}
