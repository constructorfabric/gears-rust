/// The command implementations, configuration loading and output formatting.
mod app;
mod registered_gears;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use authn_resolver_sdk::{AuthNResolverApi, AuthenticationOutcome, AuthenticationRequest};
use clap::{Parser, Subcommand};
use credstore_sdk::{
    CredStoreClientV2, CredStoreError, CredentialWrite, Fallback, PutPrecondition, SecretRef,
    SecretType, SecretValue, SecretWrite, SharingMode,
};
use figment::Figment;
use figment::providers::Serialized;
use github_mirror::domain::ports::github::ForceMode;
use github_mirror::domain::service::{CredentialRef, Service, SyncRequest};
use serde_json::Value;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use toolkit::bootstrap::AppConfig;
use toolkit::runtime::{DbOptions, HostRuntime};
use toolkit::{ClientHub, GearRegistry};
use toolkit_db::DbManager;
use toolkit_security::SecurityContext;
use toolkit_utils::SecretString;
use uuid::Uuid;

use crate::app::commands::{self, Entity};
use crate::app::config::{self, DatabasePlacement, StorageFlags};
use crate::app::output::{self, OutputFormat};

/// Mirror GitHub repositories into a local database and query them.
#[derive(Parser)]
#[command(
    name = "github-mirror",
    version,
    about = "Mirror GitHub repositories into a local database and query them"
)]
struct Cli {
    #[arg(
        long,
        global = true,
        default_value = "./github-mirror.toml",
        help = "TOML configuration file"
    )]
    config: PathBuf,

    #[arg(
        long,
        global = true,
        env = "GITHUB_TOKEN",
        hide_env_values = true,
        value_parser = |raw: &str| Ok::<_, std::convert::Infallible>(SecretString::new(raw)),
        help = "GitHub token; falls back to GITHUB_TOKEN, then ~/.github-mirror/gh_token.txt"
    )]
    token: Option<SecretString>,

    #[arg(
        long,
        global = true,
        env = "CF_PLATFORM_TOKEN",
        hide_env_values = true,
        value_parser = |raw: &str| Ok::<_, std::convert::Infallible>(SecretString::new(raw)),
        help = "Platform login token; falls back to CF_PLATFORM_TOKEN, then ~/.github-mirror/platform_token.txt"
    )]
    platform_token: Option<SecretString>,

    #[arg(
        long,
        global = true,
        env = "GITHUB_MIRROR_STORAGE_DIR",
        value_name = "DIR",
        help = "Root folder for the databases and caches; replaces server.home_dir (default ~/.github-mirror)"
    )]
    storage_dir: Option<PathBuf>,

    #[arg(
        long,
        global = true,
        env = "GITHUB_MIRROR_DATABASE_URL",
        value_name = "URL",
        help = "Database URL (sqlite://, postgres:// or mysql://); replaces gears.github-mirror.database and makes --database-placement moot"
    )]
    database_url: Option<String>,

    #[arg(
        long,
        global = true,
        value_enum,
        value_name = "MODE",
        help = "Where the SQLite file goes: per_repo (default) one per repository, per_org one per owner, shared one for all"
    )]
    database_placement: Option<DatabasePlacement>,

    #[arg(short, long, global = true, action = clap::ArgAction::Count, help = "More log output (-v, -vv, -vvv)")]
    verbose: u8,

    #[arg(
        long,
        global = true,
        help = "Log filter, e.g. info or github_mirror=debug"
    )]
    log_level: Option<String>,

    #[arg(short, long, global = true, help = "Only errors in the log output")]
    quiet: bool,

    #[arg(
        long,
        global = true,
        value_enum,
        help = "table (default for sync and status) or json (default for query)"
    )]
    output_format: Option<OutputFormat>,

    #[arg(long, help = "Print the built-in configuration template and exit")]
    print_config: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

/// The command to run.
#[derive(Subcommand)]
enum Command {
    #[command(about = "Synchronize a repository")]
    Sync {
        #[arg(help = "ORG/REPO")]
        repo: String,
        #[arg(
            long,
            help = "Walk every listing and refine every entity, keeping the HTTP cache"
        )]
        force_full: bool,
        #[arg(long, help = "Like --force-full, and also bypass the HTTP cache")]
        force: bool,
        #[arg(long, value_name = "N", help = "Tasks in flight inside this sync")]
        max_concurrent: Option<std::num::NonZeroUsize>,
        #[arg(
            long,
            value_name = "CUTOFF",
            help = "Skip closed issues and pull requests older than this: YYYY-MM-DD, Nd, Nw or Nm"
        )]
        since: Option<String>,
        #[arg(
            long,
            value_name = "TYPES",
            help = "Collect only these object types, comma-separated: issues, pull_requests (prs, pulls), commits, releases, branches, labels, milestones, github_actions (actions, gha), contributors"
        )]
        include: Option<String>,
        #[arg(
            long,
            value_name = "TYPES",
            help = "Object types to leave out, comma-separated"
        )]
        exclude: Option<String>,
        #[arg(
            long,
            value_name = "MODE",
            help = "Workflow runs and CI checks: open, all or none"
        )]
        actions_scope: Option<String>,
        #[arg(long, value_name = "MODE", help = "Reactions: open, all or none")]
        reactions_scope: Option<String>,
        #[arg(long, value_name = "MODE", help = "Timeline events: open, all or none")]
        timeline_scope: Option<String>,
        #[arg(
            long,
            value_name = "N",
            help = "Code lines kept above each inline review comment, from its diff hunk: a count, or -1 for all"
        )]
        inline_comment_snippet_before: Option<i32>,
        #[arg(
            long,
            value_name = "N",
            help = "Code lines kept below each inline review comment: a count, or -1 for all"
        )]
        inline_comment_snippet_after: Option<i32>,
    },
    #[command(about = "Continue an interrupted synchronization")]
    Resume {
        #[arg(help = "ORG/REPO")]
        repo: String,
        #[arg(
            long,
            help = "Walk every listing and refine every entity, keeping the HTTP cache"
        )]
        force_full: bool,
        #[arg(long, help = "Like --force-full, and also bypass the HTTP cache")]
        force: bool,
    },
    #[command(about = "Read mirrored data from the local database")]
    Query {
        #[arg(value_enum)]
        entity: Entity,
        #[arg(help = "ORG/REPO")]
        repo: String,
        #[arg(
            long,
            help = "Issue or pull request number, for entities that belong to one"
        )]
        number: Option<i64>,
        #[arg(long, default_value_t = 30, help = "Most rows to return")]
        limit: u64,
        #[arg(
            long,
            value_name = "CUTOFF",
            help = "Only rows GitHub changed at or after this: YYYY-MM-DD, Nd, Nw or Nm"
        )]
        since: Option<String>,
        #[arg(
            long,
            value_name = "ISO8601",
            help = "Only rows a sync wrote at or after this instant, e.g. 2026-10-08T12:00:00Z"
        )]
        extracted_since: Option<String>,
        #[arg(
            long,
            value_name = "TYPE",
            help = "Review comments on a line or a file: line or file"
        )]
        subject_type: Option<String>,
    },
    #[command(about = "Show the synchronization status of a repository")]
    Status {
        #[arg(help = "ORG/REPO")]
        repo: String,
    },
    #[command(
        name = "check-rate-limit",
        about = "Show the GitHub token's remaining REST and GraphQL quotas"
    )]
    CheckRateLimit,
    #[command(
        name = "clear-cache",
        about = "Remove everything mirrored for a repository: its data, change-detection state and cached responses"
    )]
    ClearCache {
        #[arg(help = "ORG/REPO")]
        repo: String,
    },
}

impl Command {
    fn repo(&self) -> Option<&str> {
        match self {
            Self::Sync { repo, .. }
            | Self::Resume { repo, .. }
            | Self::Query { repo, .. }
            | Self::Status { repo }
            | Self::ClearCache { repo } => Some(repo),
            Self::CheckRateLimit => None,
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(&cli);
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    if cli.print_config {
        print!("{}", config::DEFAULT_TEMPLATE);
        return Ok(());
    }
    let Some(command) = cli.command else {
        bail!("no command given; see --help");
    };

    let platform_token = config::resolve_token(cli.platform_token.as_ref(), "platform_token.txt").ok_or_else(|| {
        anyhow!(
            "no platform token: pass --platform-token, set CF_PLATFORM_TOKEN or write ~/.github-mirror/platform_token.txt"
        )
    })?;
    let github_token = config::resolve_token(cli.token.as_ref(), "gh_token.txt");
    let loaded = config::load(
        &cli.config,
        github_token.is_some(),
        StorageFlags {
            storage_dir: cli.storage_dir,
            database_url: cli.database_url,
            database_placement: cli.database_placement,
            repo: command.repo(),
        },
    )?;
    let format = cli.output_format.unwrap_or(match command {
        Command::Query { .. } => OutputFormat::Json,
        Command::Sync { .. }
        | Command::Resume { .. }
        | Command::Status { .. }
        | Command::CheckRateLimit
        | Command::ClearCache { .. } => OutputFormat::Table,
    });

    let database_file = config::sqlite_file(&loaded.app);
    let runtime = Runtime::start(loaded.app)?;
    let outcome = execute(
        &runtime,
        command,
        &platform_token,
        loaded.tenant_id,
        loaded
            .github_token_secret
            .as_deref()
            .zip(github_token.as_ref()),
        database_file.as_deref(),
    )
    .await;
    let stopped = runtime.stop().await;
    let value = match (outcome, stopped) {
        (Ok(value), Ok(())) => value,
        (Err(e), Ok(())) | (_, Err(e)) => return Err(e),
    };
    output::print(&value, format)
}

async fn execute(
    runtime: &Runtime,
    command: Command,
    platform_token: &SecretString,
    tenant_id: Uuid,
    github_token: Option<(&str, &SecretString)>,
    database_file: Option<&Path>,
) -> Result<Value> {
    let service = runtime.service().await?;
    let ctx = runtime.authenticate(platform_token.expose()).await?;
    // The tenant resolver knows only `tenant_id`, so the credential store would fail later
    // for any other tenant, without naming the reason.
    let login = ctx.subject_tenant_id();
    if login != tenant_id {
        bail!(
            "the platform token belongs to tenant {login}, but the CLI is configured for tenant \
             {tenant_id}; set `tenant_id = \"{login}\"` under [cli] in the configuration file"
        );
    }
    if let Some((key, token)) = github_token {
        runtime.save_github_token(&ctx, key, token).await?;
    }
    let credential = github_token.map(|(key, _)| CredentialRef {
        tenant_id: ctx.subject_tenant_id(),
        key: key.to_owned(),
    });
    match command {
        Command::Sync {
            repo,
            force_full,
            force,
            max_concurrent,
            since,
            include,
            exclude,
            actions_scope,
            reactions_scope,
            timeline_scope,
            inline_comment_snippet_before,
            inline_comment_snippet_after,
        } => {
            let request = commands::sync_request(
                &service,
                &commands::SyncFlags {
                    force: ForceMode::from_flags(force, force_full),
                    max_concurrent,
                    credential: credential.as_ref(),
                    since: since.as_deref(),
                    include: include.as_deref(),
                    exclude: exclude.as_deref(),
                    actions_scope: actions_scope.as_deref(),
                    reactions_scope: reactions_scope.as_deref(),
                    timeline_scope: timeline_scope.as_deref(),
                    snippet_before: inline_comment_snippet_before,
                    snippet_after: inline_comment_snippet_after,
                },
            )?;
            commands::sync(&service, &ctx, &repo, request, database_file).await
        }
        Command::Resume {
            repo,
            force_full,
            force,
        } => {
            let request = SyncRequest {
                force: ForceMode::from_flags(force, force_full),
                credential: credential.clone(),
                ..SyncRequest::default()
            };
            commands::sync(&service, &ctx, &repo, request, database_file).await
        }
        Command::Query {
            entity,
            repo,
            number,
            limit,
            since,
            extracted_since,
            subject_type,
        } => {
            commands::query(
                &service,
                &ctx,
                entity,
                &repo,
                number,
                limit,
                &commands::QueryFilters {
                    since: since.as_deref(),
                    extracted_since: extracted_since.as_deref(),
                    subject_type: subject_type.as_deref(),
                },
            )
            .await
        }
        Command::Status { repo } => commands::status(&service, &ctx, &repo, database_file).await,
        Command::ClearCache { repo } => commands::clear_cache(&service, &ctx, &repo).await,
        Command::CheckRateLimit => {
            commands::check_rate_limit(&service, &ctx, credential.as_ref()).await
        }
    }
}

fn init_logging(cli: &Cli) {
    let level = cli.log_level.clone().unwrap_or_else(|| {
        let preset = match (cli.quiet, cli.verbose) {
            (true, _) => "error",
            (false, 0) => "warn",
            (false, 1) => "info",
            (false, 2) => "debug",
            (false, _) => "trace",
        };
        preset.to_owned()
    });
    let filter = tracing_subscriber::EnvFilter::try_new(&level)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}

const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_EVERY: Duration = Duration::from_millis(50);

/// The gear runtime started in this process for one command.
struct Runtime {
    hub: Arc<ClientHub>,
    cancel: CancellationToken,
    phases: JoinHandle<Result<()>>,
}

impl Runtime {
    fn start(config: AppConfig) -> Result<Self> {
        toolkit::bootstrap::init_crypto_provider()?;
        let db = database(&config)?;
        let hub = Arc::new(ClientHub::default());
        let cancel = CancellationToken::new();
        let host = HostRuntime::new(
            GearRegistry::discover_and_build_enabled(&config)?,
            Arc::new(config),
            db,
            Arc::clone(&hub),
            cancel.clone(),
            Uuid::new_v4(),
            None,
        );
        let phases = tokio::spawn(host.run_gear_phases());
        Ok(Self {
            hub,
            cancel,
            phases,
        })
    }

    /// The CLI runs its own `HostRuntime`, so the resolver is taken from the process hub, where
    /// the in-process resolver publishes it.
    async fn authenticate(&self, platform_token: &str) -> Result<SecurityContext> {
        let authn = self
            .wait_for(ClientHub::try_get::<dyn AuthNResolverApi>)
            .await?;
        let request = AuthenticationRequest::new(platform_token);
        let presented = request.bearer_token.clone();
        let outcome = authn
            .authenticate(
                toolkit_security::PlatformSecurityContext::outbound_marker(),
                request,
            )
            .await
            .map_err(|e| anyhow!("the platform token could not be checked: {}", e.title()))?;
        match outcome {
            // Only a rejection refuses the token; the rest is a check that failed.
            AuthenticationOutcome::Authenticated(result) => {
                result.security_context(presented.as_secret()).map_err(|e| {
                    anyhow!(
                        "the AuthN resolver returned an unusable security context: {}",
                        e.title()
                    )
                })
            }
            AuthenticationOutcome::Rejected(rejection) => Err(anyhow!(
                "the platform token was refused ({})",
                rejection.reason.as_str()
            )),
            _ => Err(anyhow!("the platform token could not be checked")),
        }
    }

    async fn service(&self) -> Result<Arc<Service>> {
        self.wait_for(|hub| hub.try_get::<Service>().filter(|service| service.started()))
            .await
    }

    async fn save_github_token(
        &self,
        ctx: &SecurityContext,
        key: &str,
        token: &SecretString,
    ) -> Result<()> {
        let credstore = self
            .wait_for(ClientHub::try_get::<dyn CredStoreClientV2>)
            .await?;
        let key = SecretRef::new(key).map_err(|e| {
            anyhow!(
                "github_token_secret `{key}` is not a credential name: {}",
                CredStoreError::from(e)
            )
        })?;
        let write = |secret_type| CredentialWrite {
            secret_type,
            sharing: SharingMode::Tenant,
            fallback: Fallback::Inherit,
            expires_at: None,
            secret: SecretWrite::Set(SecretValue::from(token.expose())),
        };
        let saved = match credstore
            .put(
                ctx,
                &key,
                write(Some(SecretType::generic().into())),
                PutPrecondition::CreateOnly,
            )
            .await
            .map_err(CredStoreError::from)
        {
            // A replace names no type, so a record of any type keeps its own.
            Err(CredStoreError::AlreadyExists) => credstore
                .put(ctx, &key, write(None), PutPrecondition::Exists)
                .await
                .map_err(CredStoreError::from),
            other => other,
        };
        saved
            .map(|_| ())
            .map_err(|e| anyhow!("could not save the GitHub token in the credential store: {e}"))
    }

    async fn stop(self) -> Result<()> {
        self.cancel.cancel();
        self.phases
            .await
            .context("the gear runtime task failed")?
            .context("the gear runtime failed")
    }

    async fn wait_for<T>(&self, find: impl Fn(&ClientHub) -> Option<Arc<T>>) -> Result<Arc<T>>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;
        loop {
            if let Some(found) = find(&self.hub) {
                return Ok(found);
            }
            if self.phases.is_finished() {
                bail!("the gear runtime stopped before it was ready");
            }
            if tokio::time::Instant::now() >= deadline {
                bail!(
                    "the gear runtime was not ready after {} seconds",
                    STARTUP_TIMEOUT.as_secs()
                );
            }
            tokio::time::sleep(POLL_EVERY).await;
        }
    }
}

fn database(config: &AppConfig) -> Result<DbOptions> {
    if config.database.is_none() {
        return Ok(DbOptions::None);
    }
    let figment = Figment::new().merge(Serialized::defaults(config));
    let manager = DbManager::from_figment(figment, config.server.home_dir.clone())?;
    Ok(DbOptions::Manager(Arc::new(manager)))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a panic in these tests is the failure report"
)]
mod tests {
    use httpmock::MockServer;
    use serde_json::json;

    use super::*;

    const REPO: &str = "dtolnay/itoa";

    fn command(args: &[&str]) -> Command {
        Cli::try_parse_from(std::iter::once("github-mirror").chain(args.iter().copied()))
            .unwrap()
            .command
            .unwrap()
    }

    async fn github() -> MockServer {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method("GET").path("/repos/dtolnay/itoa");
                then.status(200).json_body(json!({
                    "id": 42,
                    "name": "itoa",
                    "full_name": "dtolnay/itoa",
                    "owner": { "login": "dtolnay" },
                    "default_branch": "master",
                    "private": false,
                    "pushed_at": "2026-10-01T00:00:00Z",
                    "stargazers_count": 1,
                    "forks_count": 0,
                    "clone_url": "https://github.com/dtolnay/itoa.git",
                    "description": "fast integer printing"
                }));
            })
            .await;
        server
            .mock_async(|when, then| {
                when.method("GET").path_prefix("/repos/dtolnay/itoa/");
                then.status(200).json_body(json!([]));
            })
            .await;
        server
            .mock_async(|when, then| {
                when.method("GET").path("/rate_limit");
                then.status(200).json_body(json!({
                    "resources": {
                        "core": { "limit": 5000, "used": 1, "remaining": 4999, "reset": 4_102_444_800_i64 }
                    }
                }));
            })
            .await;
        server
    }

    /// A runtime whose hub already holds `authn` and whose gear phases never finish:
    /// `Runtime::authenticate` without booting gears, in every feature combination.
    fn runtime_with(authn: authn_resolver_sdk::testing::MockAuthNResolver) -> Runtime {
        let hub = Arc::new(ClientHub::default());
        hub.register::<dyn AuthNResolverApi>(Arc::new(authn));
        Runtime {
            hub,
            cancel: CancellationToken::new(),
            phases: tokio::spawn(std::future::pending::<Result<()>>()),
        }
    }

    /// The resolver's rejection reaches the caller as a refusal with that reason.
    #[tokio::test]
    async fn a_rejection_is_refused_with_its_reason() {
        let authn = authn_resolver_sdk::testing::MockAuthNResolver::new();
        authn.authenticate_returns(Ok(
            authn_resolver_sdk::testing::MockAuthNResolver::rejected(
                authn_resolver_sdk::RejectionReason::Expired,
            ),
        ));
        let runtime = runtime_with(authn);

        let refused = runtime.authenticate("platform").await;

        let message = refused.err().map(|e| e.to_string());
        assert!(
            message.as_deref() == Some("the platform token was refused (expired)"),
            "a rejected platform token must be refused with the reason `expired`"
        );
    }

    /// A platform token the resolver rejects is refused. Needs the static plugin alone:
    /// with `oidc-authn` linked too the runtime does not start (a pre-existing limitation).
    #[cfg(all(feature = "static-authn", not(feature = "oidc-authn")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_platform_token_the_resolver_rejects_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let mut loaded = config::load(
            Path::new("does-not-exist.toml"),
            false,
            StorageFlags {
                storage_dir: Some(home.path().to_path_buf()),
                database_url: None,
                database_placement: None,
                repo: Some(REPO),
            },
        )
        .unwrap();
        // No token is known, so the static plugin rejects every bearer.
        loaded.app.gears.insert(
            "static-authn-plugin".to_owned(),
            json!({ "config": { "mode": "static_tokens", "tokens": [] } }),
        );
        let runtime = Runtime::start(loaded.app).unwrap();

        let refused = runtime.authenticate("platform").await;

        // An unknown token is `invalid` (not, say, `expired`).
        let message = refused.err().map(|e| e.to_string());
        assert!(
            message.as_deref() == Some("the platform token was refused (invalid)"),
            "a rejected platform token must be refused with the reason `invalid`"
        );
    }

    /// The settings of a login whose tokens belong to `tenant`, with `cli` as the `[cli]` table.
    #[cfg(all(feature = "static-authn", not(feature = "oidc-authn")))]
    fn config_of_tenant(home: &Path, tenant: Uuid, cli: &str) -> config::CliConfig {
        let toml = home.join("github-mirror.toml");
        std::fs::write(
            &toml,
            format!(
                "[cli]\n{cli}\n\
                 [gears.static-authn-plugin.config.default_identity]\n\
                 subject_tenant_id = \"{tenant}\"\n"
            ),
        )
        .unwrap();
        config::load(
            &toml,
            true,
            StorageFlags {
                storage_dir: Some(home.to_path_buf()),
                database_url: None,
                database_placement: None,
                repo: Some(REPO),
            },
        )
        .unwrap()
    }

    /// The credential store asks the tenant resolver about the tenant of the
    /// login, so the resolver has to serve that one, not the default.
    #[cfg(all(feature = "static-authn", not(feature = "oidc-authn")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_github_token_is_saved_for_the_configured_tenant() {
        let home = tempfile::tempdir().unwrap();
        let tenant = Uuid::new_v4();
        let loaded = config_of_tenant(home.path(), tenant, &format!("tenant_id = \"{tenant}\""));
        let runtime = Runtime::start(loaded.app).unwrap();
        runtime.service().await.unwrap();
        let ctx = runtime.authenticate("platform").await.unwrap();
        assert_eq!(ctx.subject_tenant_id(), tenant);

        runtime
            .save_github_token(&ctx, "github-token", &SecretString::new("ghp_one"))
            .await
            .unwrap();
        runtime.stop().await.unwrap();
    }

    /// Without the setting the command stops at once and says what to set.
    #[cfg(all(feature = "static-authn", not(feature = "oidc-authn")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_login_of_a_tenant_that_is_not_configured_is_explained() {
        let home = tempfile::tempdir().unwrap();
        let tenant = Uuid::new_v4();
        let loaded = config_of_tenant(home.path(), tenant, "");
        let expected = loaded.tenant_id;
        let runtime = Runtime::start(loaded.app).unwrap();
        let github_token = SecretString::new("ghp_one");

        let refused = execute(
            &runtime,
            command(&["status", REPO]),
            &SecretString::new("platform"),
            expected,
            Some(("github-token", &github_token)),
            None,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            refused.contains(&format!("tenant_id = \"{tenant}\"")) && refused.contains("[cli]"),
            "{refused}"
        );
        runtime.stop().await.unwrap();
    }

    /// Against the real credstore gear: a create needs a type, a replace must
    /// not name another one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_saved_github_token_can_be_replaced_and_a_bad_name_is_explained() {
        let home = tempfile::tempdir().unwrap();
        let loaded = config::load(
            Path::new("does-not-exist.toml"),
            false,
            StorageFlags {
                storage_dir: Some(home.path().to_path_buf()),
                database_url: None,
                database_placement: None,
                repo: Some(REPO),
            },
        )
        .unwrap();
        let runtime = Runtime::start(loaded.app).unwrap();
        runtime.service().await.unwrap();
        let ctx = runtime.authenticate("platform").await.unwrap();

        for token in ["ghp_one", "ghp_two"] {
            runtime
                .save_github_token(&ctx, "github-token", &SecretString::new(token))
                .await
                .unwrap();
        }

        let credstore = runtime.hub.get::<dyn CredStoreClientV2>().unwrap();
        let key = SecretRef::new("github-token").unwrap();
        let stored = credstore.get_secret(&ctx, &key).await.unwrap().unwrap();
        assert_eq!(stored.secret.as_bytes(), b"ghp_two");

        let refused = runtime
            .save_github_token(&ctx, "my token", &SecretString::new("ghp_one"))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("my token") && refused.contains("invalid characters"),
            "{refused}"
        );
        runtime.stop().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_command_runs_against_a_mirror_of_a_mocked_repository() {
        let github = github().await;
        let home = tempfile::tempdir().unwrap();
        let mut loaded = config::load(
            Path::new("does-not-exist.toml"),
            false,
            StorageFlags {
                storage_dir: Some(home.path().to_path_buf()),
                database_url: None,
                database_placement: None,
                repo: Some(REPO),
            },
        )
        .unwrap();
        loaded.app.gears.get_mut("github-mirror").unwrap()["config"]["api_base_url"] =
            json!(github.base_url());
        let database_file = config::sqlite_file(&loaded.app);
        let database = database_file.as_deref();
        let tenant_id = loaded.tenant_id;
        let runtime = Runtime::start(loaded.app).unwrap();
        let token = SecretString::new("platform");
        let run = |args: &'static [&'static str]| {
            execute(&runtime, command(args), &token, tenant_id, None, database)
        };

        let synced = run(&[
            "sync",
            REPO,
            "--include",
            "issues",
            "--exclude",
            "commits",
            "--since",
            "30d",
            "--actions-scope",
            "none",
            "--reactions-scope",
            "open",
            "--timeline-scope",
            "none",
            "--inline-comment-snippet-before",
            "2",
            "--inline-comment-snippet-after",
            "2",
        ])
        .await
        .unwrap();
        assert_eq!(synced["repository"]["repository"], REPO);
        assert_eq!(synced["repository"]["status"], "complete");

        let status = run(&["status", REPO]).await.unwrap();
        assert_eq!(
            status["repository"]["session_id"],
            synced["repository"]["session_id"]
        );
        assert!(status["storage"]["database_bytes"].as_u64().unwrap() > 0);

        let repos = run(&["query", "repos", REPO]).await.unwrap();
        assert_eq!(repos[0]["full_name"], REPO);
        for args in [
            &["query", "issues", REPO][..],
            &["query", "prs", REPO],
            &["query", "commits", REPO],
            &["query", "contributors", REPO],
            &["query", "conversations", REPO],
            &["query", "branches", REPO],
            &["query", "labels", REPO],
            &["query", "milestones", REPO],
            &["query", "releases", REPO],
            &["query", "workflow_runs", REPO],
            &["query", "comments", REPO, "--number", "1"],
            &["query", "review-threads", REPO, "--number", "1"],
            &["query", "reviews", REPO, "--number", "1"],
            &[
                "query",
                "review-comments",
                REPO,
                "--number",
                "1",
                "--subject-type",
                "line",
            ],
            &["query", "reactions", REPO, "--number", "1"],
            &["query", "timeline", REPO, "--number", "1"],
        ] {
            assert_eq!(run(args).await.unwrap(), json!([]), "{args:?}");
        }
        assert!(
            run(&["query", "issues", REPO, "--subject-type", "line"])
                .await
                .is_err()
        );
        assert!(
            run(&["query", "repos", REPO, "--since", "7d"])
                .await
                .is_err()
        );
        assert!(run(&["query", "comments", REPO]).await.is_err());

        let quotas = run(&["check-rate-limit"]).await.unwrap();
        assert_eq!(quotas[0]["resource"], "core");
        assert_eq!(quotas[0]["remaining"], 4999);

        let cleared = run(&["clear-cache", REPO]).await.unwrap();
        assert!(cleared["rows_removed"].as_u64().unwrap() > 0);

        runtime.stop().await.unwrap();
    }
}
