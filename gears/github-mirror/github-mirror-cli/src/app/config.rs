use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use figment::Figment;
use figment::providers::Serialized;
use github_mirror::domain::validate::validate_repo_path;
use serde::Deserialize;
use serde_json::{Value, json};
use toolkit::bootstrap::AppConfig;
use toolkit_security::constants::DEFAULT_TENANT_ID;
use toolkit_utils::SecretString;
use uuid::Uuid;

/// The built-in configuration that `--print-config` prints.
pub const DEFAULT_TEMPLATE: &str = include_str!("../default_config.toml");

/// The runtime configuration plus the CLI's own settings.
pub struct CliConfig {
    /// The settings the gear runtime starts with.
    pub app: AppConfig,
    /// The one tenant the tenant resolver serves; the platform token must belong to it.
    pub tenant_id: Uuid,
    /// The name of the credential-store secret the GitHub token is saved in, when a token is given.
    pub github_token_secret: Option<String>,
}

/// Where the SQLite database file lives.
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatabasePlacement {
    /// One file per repository.
    #[value(name = "per_repo")]
    PerRepo,
    /// One file per organization.
    #[value(name = "per_org")]
    PerOrg,
    /// One file for every repository.
    #[value(name = "shared")]
    Shared,
}

/// The storage flags that override the configuration.
pub struct StorageFlags<'a> {
    /// The folder for the database and the HTTP cache.
    pub storage_dir: Option<PathBuf>,
    /// A database URL to use instead of a SQLite file.
    pub database_url: Option<String>,
    /// Where the SQLite file goes.
    pub database_placement: Option<DatabasePlacement>,
    /// The repository the command works on, for per-repository placement.
    pub repo: Option<&'a str>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CliTable {
    tenant_id: Option<Uuid>,
    database_placement: Option<DatabasePlacement>,
}

/// Merge the configuration file and the flags over the built-in template.
pub fn load(path: &Path, has_github_token: bool, storage: StorageFlags<'_>) -> Result<CliConfig> {
    let mut merged: Value =
        toml::from_str(DEFAULT_TEMPLATE).context("the built-in configuration does not parse")?;
    if path.is_file() {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let overrides: Value = toml::from_str(&text)
            .with_context(|| format!("{} is not valid TOML", path.display()))?;
        merge(&mut merged, overrides);
    }

    let cli = take_cli_table(&mut merged)?;
    let tenant_id = place_tenant(&mut merged, cli.tenant_id)?;
    if let Some(dir) = storage.storage_dir {
        merged["server"]["home_dir"] = Value::String(dir.to_string_lossy().into_owned());
    }
    place_database(
        &mut merged,
        storage.database_url,
        storage
            .database_placement
            .or(cli.database_placement)
            .unwrap_or(DatabasePlacement::PerRepo),
        storage.repo,
    )?;
    let github_token_secret = has_github_token
        .then(|| github_token_secret(&merged))
        .transpose()?;
    drop_github_token(&mut merged);
    expand_home_dir(&mut merged)?;

    let app: AppConfig = Figment::new()
        .merge(Serialized::defaults(AppConfig::default()))
        .merge(Serialized::defaults(merged))
        .extract()
        .context("the configuration does not match the runtime's settings")?;
    Ok(CliConfig {
        app,
        tenant_id,
        github_token_secret,
    })
}

/// The SQLite database file the configuration points to, if any.
pub fn sqlite_file(app: &AppConfig) -> Option<PathBuf> {
    let database = app.gears.get("github-mirror")?.get("database")?;
    if let Some(dsn) = database.get("dsn").and_then(Value::as_str) {
        let path = dsn
            .strip_prefix("sqlite://")
            .or_else(|| dsn.strip_prefix("sqlite:"))?
            .split('?')
            .next()?;
        return (!path.is_empty() && path != ":memory:").then(|| PathBuf::from(path));
    }
    let file = database
        .get("path")
        .or_else(|| database.get("file"))?
        .as_str()?;
    let path = PathBuf::from(file);
    Some(if path.is_absolute() {
        path
    } else {
        app.server.home_dir.join("github-mirror").join(path)
    })
}

/// The token from the flag or the environment, else from `~/.github-mirror/<file_name>`.
pub fn resolve_token(given: Option<&SecretString>, file_name: &str) -> Option<SecretString> {
    if let Some(token) = given.and_then(trimmed) {
        return Some(token);
    }
    let path = user_home().ok()?.join(".github-mirror").join(file_name);
    std::fs::read_to_string(path)
        .ok()
        .map(SecretString::new)
        .and_then(|token| trimmed(&token))
}

fn trimmed(token: &SecretString) -> Option<SecretString> {
    let text = token.expose().trim();
    (!text.is_empty()).then(|| SecretString::new(text))
}

fn merge(base: &mut Value, overrides: Value) {
    match (base, overrides) {
        (Value::Object(base), Value::Object(overrides)) => {
            for (key, value) in overrides {
                match base.get_mut(&key) {
                    Some(slot) => merge(slot, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (base, overrides) => *base = overrides,
    }
}

fn take_cli_table(config: &mut Value) -> Result<CliTable> {
    match config.as_object_mut().and_then(|root| root.remove("cli")) {
        Some(cli) => serde_json::from_value(cli).context("the [cli] table is not valid"),
        None => Ok(CliTable::default()),
    }
}

/// Make the tenant resolver's plugin serve the tenant of the CLI, `cli.tenant_id` or the
/// platform's default, and return it. The gears ask the resolver about the tenant of the
/// login, which is only known once they run.
fn place_tenant(config: &mut Value, tenant_id: Option<Uuid>) -> Result<Uuid> {
    let tenant_id = tenant_id.unwrap_or(DEFAULT_TENANT_ID);
    let plugin = config
        .pointer("/gears/single-tenant-tr-plugin/config/tenant_id")
        .map(Uuid::deserialize)
        .transpose()
        .context("gears.single-tenant-tr-plugin.config.tenant_id is not a UUID")?;
    if let Some(plugin) = plugin
        && plugin != tenant_id
    {
        bail!(
            "gears.single-tenant-tr-plugin.config.tenant_id is {plugin}, but the CLI is \
             configured for tenant {tenant_id}; set the tenant only as `tenant_id` under [cli]"
        );
    }
    let plugin = json!({ "config": { "tenant_id": tenant_id } });
    merge(
        config,
        json!({ "gears": { "single-tenant-tr-plugin": plugin } }),
    );
    Ok(tenant_id)
}

fn place_database(
    config: &mut Value,
    url: Option<String>,
    placement: DatabasePlacement,
    repo: Option<&str>,
) -> Result<()> {
    let database = config
        .pointer_mut("/gears/github-mirror/database")
        .ok_or_else(|| anyhow!("gears.github-mirror.database is missing"))?;
    if let Some(url) = url {
        *database = json!({ "dsn": url });
        return Ok(());
    }
    let (Some(file), Some(repo)) = (
        database
            .get("file")
            .and_then(Value::as_str)
            .map(str::to_owned),
        repo,
    ) else {
        return Ok(());
    };
    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| anyhow!("`{repo}` is not ORG/REPO"))?;
    validate_repo_path(owner, name).map_err(|e| anyhow!("`{repo}`: {e}"))?;
    let folder = match placement {
        DatabasePlacement::Shared => return Ok(()),
        DatabasePlacement::PerOrg => owner.to_owned(),
        DatabasePlacement::PerRepo => format!("{owner}_{name}"),
    };
    database["file"] = Value::String(format!("cache/{folder}/{file}"));
    Ok(())
}

#[derive(Deserialize)]
struct GithubTokenSecret {
    key: String,
}

fn github_token_secret(config: &Value) -> Result<String> {
    let secret = config
        .pointer("/gears/github-mirror/config/github_token_secret")
        .cloned()
        .ok_or_else(|| anyhow!("gears.github-mirror.config.github_token_secret is missing"))?;
    let secret: GithubTokenSecret = serde_json::from_value(secret)
        .context("gears.github-mirror.config.github_token_secret is not valid")?;
    Ok(secret.key)
}

fn drop_github_token(config: &mut Value) {
    if let Some(gear) = config
        .pointer_mut("/gears/github-mirror/config")
        .and_then(Value::as_object_mut)
    {
        gear.remove("github_token_secret");
    }
}

fn expand_home_dir(config: &mut Value) -> Result<()> {
    let Some(home_dir) = config.pointer_mut("/server/home_dir") else {
        return Ok(());
    };
    let Some(raw) = home_dir.as_str() else {
        bail!("server.home_dir must be a string");
    };
    let path = match raw.strip_prefix("~/") {
        Some(rest) => user_home()?.join(rest),
        None if raw == "~" => user_home()?,
        None => PathBuf::from(raw),
    };
    std::fs::create_dir_all(&path).with_context(|| format!("cannot create {}", path.display()))?;
    *home_dir = Value::String(path.to_string_lossy().into_owned());
    Ok(())
}

fn user_home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| {
            anyhow!("cannot find the home directory: neither HOME nor USERPROFILE is set")
        })
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a panic in these tests is the failure report"
)]
mod tests {
    use super::*;

    fn scratch_dir() -> PathBuf {
        std::env::temp_dir().join(format!("github-mirror-cli-{}", Uuid::new_v4().simple()))
    }

    fn flags(
        dir: &Path,
        placement: Option<DatabasePlacement>,
        repo: Option<&'static str>,
    ) -> StorageFlags<'static> {
        StorageFlags {
            storage_dir: Some(dir.to_path_buf()),
            database_url: None,
            database_placement: placement,
            repo,
        }
    }

    fn database_file(
        dir: &Path,
        placement: Option<DatabasePlacement>,
        repo: Option<&'static str>,
    ) -> Option<PathBuf> {
        let loaded = load(
            Path::new("does-not-exist.toml"),
            false,
            flags(dir, placement, repo),
        )
        .unwrap();
        sqlite_file(&loaded.app)
    }

    fn remove(dir: &Path) {
        if dir.exists() {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    fn under_cache(dir: &Path, folder: &str) -> PathBuf {
        dir.join("github-mirror")
            .join("cache")
            .join(folder)
            .join("github_mirror.db")
    }

    #[test]
    fn per_repo_is_the_default_and_names_the_file_after_owner_and_repository() {
        let dir = scratch_dir();
        assert_eq!(
            database_file(&dir, None, Some("dtolnay/itoa")),
            Some(under_cache(&dir, "dtolnay_itoa"))
        );
        remove(&dir);
    }

    #[test]
    fn per_org_and_shared_place_the_file_by_owner_or_once_for_all() {
        let dir = scratch_dir();
        assert_eq!(
            database_file(&dir, Some(DatabasePlacement::PerOrg), Some("dtolnay/itoa")),
            Some(under_cache(&dir, "dtolnay"))
        );
        let shared = dir.join("github-mirror").join("github_mirror.db");
        assert_eq!(
            database_file(&dir, Some(DatabasePlacement::Shared), Some("dtolnay/itoa")),
            Some(shared.clone())
        );
        assert_eq!(database_file(&dir, None, None), Some(shared));
        remove(&dir);
    }

    #[test]
    fn a_database_url_replaces_the_file_and_makes_placement_moot() {
        let dir = scratch_dir();
        let postgres = load(
            Path::new("does-not-exist.toml"),
            false,
            StorageFlags {
                storage_dir: Some(dir.clone()),
                database_url: Some("postgres://u:p@db.local/mirror".to_owned()),
                database_placement: Some(DatabasePlacement::PerRepo),
                repo: Some("dtolnay/itoa"),
            },
        )
        .unwrap();
        assert_eq!(sqlite_file(&postgres.app), None);

        let by_url = dir.join("by-url.db");
        let sqlite = load(
            Path::new("does-not-exist.toml"),
            false,
            StorageFlags {
                storage_dir: Some(dir.clone()),
                database_url: Some(format!("sqlite://{}?mode=rwc", by_url.display())),
                database_placement: None,
                repo: Some("dtolnay/itoa"),
            },
        )
        .unwrap();
        assert_eq!(sqlite_file(&sqlite.app), Some(by_url));
        remove(&dir);
    }

    #[test]
    fn the_flag_beats_the_toml_placement() {
        let dir = scratch_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let toml = dir.join("github-mirror.toml");
        std::fs::write(&toml, "[cli]\ndatabase_placement = \"shared\"\n").unwrap();

        let from_toml = load(&toml, false, flags(&dir, None, Some("dtolnay/itoa"))).unwrap();
        assert_eq!(
            sqlite_file(&from_toml.app),
            Some(dir.join("github-mirror").join("github_mirror.db"))
        );
        let from_flag = load(
            &toml,
            false,
            flags(&dir, Some(DatabasePlacement::PerRepo), Some("dtolnay/itoa")),
        )
        .unwrap();
        assert_eq!(
            sqlite_file(&from_flag.app),
            Some(under_cache(&dir, "dtolnay_itoa"))
        );
        remove(&dir);
    }

    /// Load `toml` and return what the tenant resolver's plugin is configured to serve.
    fn served_tenant(toml: &str) -> Result<Option<String>> {
        let dir = scratch_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("github-mirror.toml");
        std::fs::write(&file, toml).unwrap();
        let loaded = load(&file, false, flags(&dir, None, None));
        remove(&dir);
        Ok(loaded?
            .app
            .gears
            .get("single-tenant-tr-plugin")
            .and_then(|gear| gear.pointer("/config/tenant_id"))
            .and_then(Value::as_str)
            .map(str::to_owned))
    }

    const TENANT: &str = "7f0c6d5e-3b1a-4c29-8e57-2d9a6b40c813";
    const OTHER: &str = "1b2c3d4e-5f60-4718-9a2b-3c4d5e6f7081";

    #[test]
    fn the_tenant_resolver_serves_the_tenant_of_the_cli() {
        let served = served_tenant(&format!("[cli]\ntenant_id = \"{TENANT}\"\n")).unwrap();
        assert_eq!(served.as_deref(), Some(TENANT));
    }

    #[test]
    fn two_different_tenants_are_refused() {
        let plugin = |tenant| {
            format!(
                "[gears.single-tenant-tr-plugin.config]\nname = \"T\"\ntenant_id = \"{tenant}\"\n"
            )
        };
        let same = format!("[cli]\ntenant_id = \"{TENANT}\"\n{}", plugin(TENANT));
        assert_eq!(served_tenant(&same).unwrap().as_deref(), Some(TENANT));

        let different = format!("[cli]\ntenant_id = \"{TENANT}\"\n{}", plugin(OTHER));
        let refused = served_tenant(&different).unwrap_err().to_string();
        assert!(
            refused.contains(TENANT) && refused.contains(OTHER),
            "{refused}"
        );
    }

    /// `cli.tenant_id` is the only place for the tenant, also where the plugin alone has one.
    #[test]
    fn a_tenant_set_only_for_the_plugin_is_refused() {
        let plugin = format!(
            "[gears.single-tenant-tr-plugin.config]\nname = \"T\"\ntenant_id = \"{TENANT}\"\n"
        );
        let refused = served_tenant(&plugin).unwrap_err().to_string();
        assert!(
            refused.contains(TENANT) && refused.contains("[cli]"),
            "{refused}"
        );
    }

    #[test]
    fn a_repository_name_that_is_not_a_safe_path_is_refused_before_any_file_is_chosen() {
        let dir = scratch_dir();
        assert!(
            load(
                Path::new("does-not-exist.toml"),
                false,
                flags(&dir, None, Some("../x"))
            )
            .is_err()
        );
        assert!(!dir.exists());
    }
}
