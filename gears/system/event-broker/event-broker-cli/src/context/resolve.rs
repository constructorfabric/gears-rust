//! Merging command-line flags, the environment and the config file into one
//! set of settings.

use std::collections::HashMap;
use std::fmt;
use std::io::{ErrorKind, IsTerminal, Read as _};
use std::path::{Path, PathBuf};

use toolkit_security::tls::TlsBundle;
use uuid::Uuid;

use super::file::{
    ContextEntry, ContextFile, ContextFileError, ContextIdentity, ContextTls, IdentityNames,
};
use crate::exit::ExitCode;
use crate::identity::{Identity, TokenClaimsError, token_claims};
use crate::output::OutputFormat;
use crate::signin::{Credential, SignInError, StaticToken, TokenSource};
use crate::transport::{BrokerEndpoint, RawBrokerUrl, TLS_BUNDLE};
use secrecy::ExposeSecret;

const BROKER_FLAG: &str = "--broker";
const REGISTRY_FLAG: &str = "--registry";
const CONFIG_FLAG: &str = "--config";
const CONTEXT_FLAG: &str = "--context";
const OUTPUT_FLAG: &str = "-o";
const AUTH_FLAG: &str = "--auth";
const IDENTITY_SUBJECT_FLAG: &str = "--identity-subject";
const TOKEN_ENV_FLAG: &str = "--token-env";
const TOKEN_FILE_FLAG: &str = "--token-file";
const CONFIG_VAR: &str = "EVENTCTL_CONFIG";
const CONTEXT_VAR: &str = "EVENTCTL_CONTEXT";
/// The config file's path inside the user's config dir.
const DEFAULT_FILE: &str = "eventctl/config.yaml";
const BROKER_VAR: &str = "EVENTCTL_BROKER";
const REGISTRY_VAR: &str = "EVENTCTL_REGISTRY";
const TOKEN_VAR: &str = "EVENTCTL_TOKEN";
const SUBJECT_VAR: &str = "EVENTCTL_IDENTITY_SUBJECT";
const TENANT_VAR: &str = "EVENTCTL_IDENTITY_TENANT";

/// What stdout is connected to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdoutKind {
    /// A terminal, read by a person.
    Terminal,
    /// Anything else: a pipe, a file or a closed descriptor.
    Pipe,
}

/// The process environment as captured once at start: its variables, what
/// stdout is connected to, the user's config dir and the user's data dir.
#[derive(Clone)]
pub struct Environment {
    vars: HashMap<String, String>,
    stdout: StdoutKind,
    config_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
}

impl Environment {
    /// Captures the running process's environment, the user's config dir
    /// (`dirs::config_dir`) and the user's data dir (`dirs::data_local_dir`).
    /// A variable whose name or value is not UTF-8 is left out, as if unset.
    #[must_use]
    pub fn capture() -> Self {
        let vars = std::env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .collect();
        let stdout = if std::io::stdout().is_terminal() {
            StdoutKind::Terminal
        } else {
            StdoutKind::Pipe
        };
        Self {
            vars,
            stdout,
            config_dir: dirs::config_dir(),
            data_dir: dirs::data_local_dir(),
        }
    }

    /// An environment holding exactly `vars`, whose stdout is `stdout`, with
    /// no config dir and no data dir.
    #[must_use]
    pub const fn from_vars(vars: HashMap<String, String>, stdout: StdoutKind) -> Self {
        Self {
            vars,
            stdout,
            config_dir: None,
            data_dir: None,
        }
    }

    /// This environment with `dir` as the user's config dir.
    #[must_use]
    pub fn with_config_dir(self, dir: PathBuf) -> Self {
        Self {
            config_dir: Some(dir),
            ..self
        }
    }

    /// The value of the variable `name`, if set.
    #[must_use]
    pub fn var(&self, name: &str) -> Option<&str> {
        self.vars.get(name).map(String::as_str)
    }

    /// What stdout is connected to.
    #[must_use]
    pub const fn stdout(&self) -> StdoutKind {
        self.stdout
    }

    /// The user's config dir, if there is one.
    #[must_use]
    pub fn config_dir(&self) -> Option<&Path> {
        self.config_dir.as_deref()
    }

    /// The user's data dir, if there is one.
    #[must_use]
    pub fn data_dir(&self) -> Option<&Path> {
        self.data_dir.as_deref()
    }
}

// Variable values can be secrets (the bearer token), so only names are shown.
impl fmt::Debug for Environment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut names: Vec<&str> = self.vars.keys().map(String::as_str).collect();
        names.sort_unstable();
        f.debug_struct("Environment")
            .field("vars", &names)
            .field("stdout", &self.stdout)
            .field("config_dir", &self.config_dir)
            .field("data_dir", &self.data_dir)
            .finish()
    }
}

/// The settings given on the command line; `None` means not given.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Flags {
    pub broker: Option<RawBrokerUrl>,
    pub registry: Option<RawBrokerUrl>,
    pub output: Option<OutputFormat>,
    pub config: Option<PathBuf>,
    pub context: Option<String>,
}

/// Everything a command needs to reach the broker as the caller, and where
/// each setting was read from.
#[derive(Debug, Clone)]
pub struct ResolvedContext {
    broker: BrokerEndpoint,
    broker_origin: SettingOrigin,
    registry: Option<BrokerEndpoint>,
    registry_origin: Option<SettingOrigin>,
    output: OutputFormat,
    output_origin: OutputOrigin,
    credential: Credential,
    credential_source: TokenSource,
    credential_origin: CredentialOrigin,
    identity: Identity,
    identity_origin: IdentityOrigin,
    context_name: Option<String>,
    config_path: Option<PathBuf>,
}

impl ResolvedContext {
    /// The broker to call.
    #[must_use]
    pub const fn broker(&self) -> &BrokerEndpoint {
        &self.broker
    }

    /// Where the broker URL came from.
    #[must_use]
    pub const fn broker_origin(&self) -> &SettingOrigin {
        &self.broker_origin
    }

    /// The types registry to call, when a source names one.
    #[must_use]
    pub const fn registry(&self) -> Option<&BrokerEndpoint> {
        self.registry.as_ref()
    }

    /// Where the registry URL came from, when one is set.
    #[must_use]
    pub const fn registry_origin(&self) -> Option<&SettingOrigin> {
        self.registry_origin.as_ref()
    }

    /// The stdout format.
    #[must_use]
    pub const fn output(&self) -> OutputFormat {
        self.output
    }

    /// Whether the format came from the flag or the stdout default.
    #[must_use]
    pub const fn output_origin(&self) -> OutputOrigin {
        self.output_origin
    }

    /// The credential to send.
    #[must_use]
    pub const fn credential(&self) -> &Credential {
        &self.credential
    }

    /// Where the token is read from: a variable's name or a file's path, the
    /// path joined to the config file's directory when it was relative.
    #[must_use]
    pub const fn credential_source(&self) -> &TokenSource {
        &self.credential_source
    }

    /// Whether the credential came from the variable or the context.
    #[must_use]
    pub const fn credential_origin(&self) -> &CredentialOrigin {
        &self.credential_origin
    }

    /// The principal the SDK calls run as.
    #[must_use]
    pub const fn identity(&self) -> &Identity {
        &self.identity
    }

    /// Whether the identity came from the variables or the context.
    #[must_use]
    pub const fn identity_origin(&self) -> &IdentityOrigin {
        &self.identity_origin
    }

    /// The selected context's name, when one is selected.
    #[must_use]
    pub fn context_name(&self) -> Option<&str> {
        self.context_name.as_deref()
    }

    /// The config file's path, when there is one.
    #[must_use]
    pub fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }
}

/// The credential one `auth token` run prints, resolved without a broker or
/// an identity.
#[derive(Debug, Clone)]
pub struct ResolvedToken {
    credential: Credential,
}

impl ResolvedToken {
    /// The credential to print.
    #[must_use]
    pub const fn credential(&self) -> &Credential {
        &self.credential
    }
}

/// The principal one `auth whoami` run reports, and its stdout format,
/// resolved without a broker.
#[derive(Debug, Clone)]
pub struct ResolvedWhoami {
    identity: Identity,
    output: OutputFormat,
}

impl ResolvedWhoami {
    /// The principal the run acts as.
    #[must_use]
    pub const fn identity(&self) -> &Identity {
        &self.identity
    }

    /// The stdout format.
    #[must_use]
    pub const fn output(&self) -> OutputFormat {
        self.output
    }
}

/// The largest local file a run reads whole: config files and token files
/// are human-scale, and a larger one is a mistake or a device, which would
/// otherwise hang or exhaust the run.
pub const MAX_LOCAL_READ_BYTES: u64 = 1_048_576;

/// Why a capped local read failed.
#[derive(Debug, thiserror::Error)]
pub enum ReadCappedError {
    /// The file could not be opened or read.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// More than [`MAX_LOCAL_READ_BYTES`] arrived.
    #[error("larger than the 1 MiB cap")]
    TooLarge,
}

/// Reads the local file at `path` whole, refusing anything larger than
/// [`MAX_LOCAL_READ_BYTES`]: it reads through `Read::take(cap + 1)`, so a
/// device or a file that grows while it is read is caught without trusting
/// the file's metadata.
///
/// # Errors
///
/// [`ReadCappedError::Io`] when the file cannot be opened or read, and
/// [`ReadCappedError::TooLarge`] when more than the cap arrives.
pub fn read_capped(path: &Path) -> Result<String, ReadCappedError> {
    let mut file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_LOCAL_READ_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_LOCAL_READ_BYTES {
        return Err(ReadCappedError::TooLarge);
    }
    // The same answer `read_to_string` gave: invalid UTF-8 as an
    // `InvalidData` io error.
    String::from_utf8(bytes).map_err(|_| {
        ReadCappedError::Io(std::io::Error::new(
            ErrorKind::InvalidData,
            "stream did not contain valid UTF-8",
        ))
    })
}

/// Merges flags, the environment and the selected context of the config
/// file into one [`ResolvedContext`]. Per setting a flag wins over its
/// `EVENTCTL_<SETTING>` variable, which wins over the context. It is the only
/// reader of the three.
#[derive(Debug, Clone)]
pub struct ContextResolver {
    env: Environment,
}

/// The settings every command reads before anything else: the config file
/// and the selected context. A command that needs no broker and no identity
/// never goes past them.
struct Settings {
    file: ConfigLayer,
    selected: ContextLayer,
}

/// The credential and where it was read from.
struct ResolvedCredential {
    credential: Credential,
    source: TokenSource,
    origin: CredentialOrigin,
}

impl ContextResolver {
    /// A resolver reading `env`.
    #[must_use]
    pub const fn new(env: Environment) -> Self {
        Self { env }
    }

    /// The output format when no flag names one: a table on a terminal, JSON
    /// on a pipe.
    #[must_use]
    pub const fn default_output(&self) -> OutputFormat {
        match self.env.stdout() {
            StdoutKind::Terminal => OutputFormat::Table,
            StdoutKind::Pipe => OutputFormat::Json,
        }
    }

    /// Reads the config file and selects a context, then resolves the
    /// broker, then the credential, then the identity, then refuses a
    /// clear-text credential to a remote host unless the selected context
    /// allows it - the broker's endpoint and, when a source sets one, the
    /// registry's too.
    ///
    /// # Errors
    ///
    /// [`ResolveError`] for a config file that cannot be read or is invalid,
    /// a selected context that does not exist, the first setting that is
    /// missing or invalid, or a credential that would be sent in clear text
    /// to a remote host.
    pub fn resolve(&self, flags: &Flags) -> Result<ResolvedContext, ResolveError> {
        let settings = self.settings(flags)?;
        let (broker, broker_origin) = self.broker(flags, &settings.selected)?;
        let broker = Self::broker_tls(broker, &settings.selected)?;
        let resolved_credential = self.credential(&settings.selected)?;
        let token = resolved_credential.credential.bearer();
        let (identity, identity_origin) =
            self.identity(&settings.selected, token.expose_secret())?;
        // Runs before any client is built, and only now that a credential
        // exists: with none, the run still ends with the no-credential error.
        if broker.refuses_credential(settings.selected.allow_insecure_http()) {
            return Err(ResolveError::ClearTextCredential { endpoint: broker });
        }
        // The registry receives the caller's bearer too, so the same policy
        // runs on its endpoint when one is set.
        let (registry, registry_origin) = self.registry_setting(flags, &settings.selected)?;
        if let Some(registry) = &registry
            && registry.refuses_credential(settings.selected.allow_insecure_http())
        {
            return Err(ResolveError::ClearTextCredential {
                endpoint: registry.clone(),
            });
        }
        let (output, output_origin) = self.output(flags);
        Ok(ResolvedContext {
            broker,
            broker_origin,
            registry,
            registry_origin,
            output,
            output_origin,
            credential: resolved_credential.credential,
            credential_source: resolved_credential.source,
            credential_origin: resolved_credential.origin,
            identity,
            identity_origin,
            context_name: settings.selected.name().map(str::to_owned),
            config_path: settings.file.path().map(Path::to_path_buf),
        })
    }

    /// The credential `auth token` prints: the config file, the selected
    /// context and the token. It never needs a broker or an identity.
    ///
    /// # Errors
    ///
    /// [`ResolveError`] for a config file that cannot be read or is invalid,
    /// a selected context that does not exist, or a credential that is
    /// missing or cannot be read.
    pub fn resolve_token(&self, flags: &Flags) -> Result<ResolvedToken, ResolveError> {
        let settings = self.settings(flags)?;
        let resolved_credential = self.credential(&settings.selected)?;
        Ok(ResolvedToken {
            credential: resolved_credential.credential,
        })
    }

    /// The principal `auth whoami` reports: the credential, the identity
    /// (the token's claims when the context names claims) and the output
    /// format. It never needs a broker.
    ///
    /// # Errors
    ///
    /// [`ResolveError`] for a config file that cannot be read or is invalid,
    /// a selected context that does not exist, a credential or an identity
    /// that is missing or invalid.
    pub fn resolve_whoami(&self, flags: &Flags) -> Result<ResolvedWhoami, ResolveError> {
        let settings = self.settings(flags)?;
        let resolved_credential = self.credential(&settings.selected)?;
        let token = resolved_credential.credential.bearer();
        let (identity, _) = self.identity(&settings.selected, token.expose_secret())?;
        let (output, _) = self.output(flags);
        Ok(ResolvedWhoami { identity, output })
    }

    /// The settings every command reads: the config file and the selected
    /// context.
    fn settings(&self, flags: &Flags) -> Result<Settings, ResolveError> {
        let file = self.config_file(flags)?;
        let selected = self.selected_context(flags, &file)?;
        Ok(Settings { file, selected })
    }

    /// The credential of the selected context: the token read from its
    /// source.
    fn credential(&self, selected: &ContextLayer) -> Result<ResolvedCredential, ResolveError> {
        let (source, origin) = self.credential_source(selected);
        let token = StaticToken::read(&source, |token_source| self.lookup(token_source))?;
        Ok(ResolvedCredential {
            credential: Credential::StaticBearer(token),
            source,
            origin,
        })
    }

    /// The output format: the flag, else the stdout default.
    fn output(&self, flags: &Flags) -> (OutputFormat, OutputOrigin) {
        match flags.output {
            Some(output) => (output, OutputOrigin::Flag),
            None => (self.default_output(), OutputOrigin::Default),
        }
    }

    /// The config file the flags and the environment name, parsed. `None`
    /// when the default path has no file or there is no config dir; a named
    /// file must be readable and valid.
    ///
    /// # Errors
    ///
    /// [`ResolveError`] when a named file cannot be read or is invalid.
    pub fn read(&self, flags: &Flags) -> Result<Option<(PathBuf, ContextFile)>, ResolveError> {
        match self.config_file(flags)? {
            ConfigLayer::Absent => Ok(None),
            ConfigLayer::Loaded(loaded) => Ok(Some((loaded.path, loaded.file))),
        }
    }

    /// The config file a write verb (`context set`, `context use`) reads and
    /// rewrites: `--config`, else `EVENTCTL_CONFIG`, else the default path;
    /// an empty value counts as unset. Unlike a read, no source naming a file
    /// is an error: there would be nowhere to write.
    ///
    /// # Errors
    ///
    /// [`ResolveError::NoConfigDir`] when no source names a file, and
    /// [`ResolveError::NotUtf8Path`] when `--config` names a file whose path
    /// is not valid UTF-8.
    pub fn config_path(&self, flags: &Flags) -> Result<(PathBuf, ConfigSource), ResolveError> {
        if flags
            .config
            .as_deref()
            .is_some_and(|path| path.to_str().is_none())
        {
            return Err(ResolveError::NotUtf8Path {
                origin: SettingOrigin::Flag(CONFIG_FLAG),
            });
        }
        self.named_file(flags).ok_or(ResolveError::NoConfigDir)
    }

    /// The config file's path and where it was named: `--config`, else
    /// `EVENTCTL_CONFIG`, else the default path; an empty value counts as
    /// unset. `None` when no source names a file.
    fn named_file(&self, flags: &Flags) -> Option<(PathBuf, ConfigSource)> {
        let flag = flags
            .config
            .as_deref()
            .filter(|path| !path.as_os_str().is_empty());
        let var = self.env.var(CONFIG_VAR).filter(|path| !path.is_empty());
        match (flag, var, self.env.config_dir()) {
            (Some(path), _, _) => Some((path.to_owned(), ConfigSource::Flag)),
            (None, Some(path), _) => Some((PathBuf::from(path), ConfigSource::Var)),
            (None, None, Some(dir)) => Some((dir.join(DEFAULT_FILE), ConfigSource::Default)),
            (None, None, None) => None,
        }
    }

    /// The config file: [`ContextResolver::named_file`]'s path, read and
    /// parsed. A missing default file means no file.
    fn config_file(&self, flags: &Flags) -> Result<ConfigLayer, ResolveError> {
        let Some((path, from)) = self.named_file(flags) else {
            return Ok(ConfigLayer::Absent);
        };
        let text = match read_capped(&path) {
            Ok(text) => text,
            Err(ReadCappedError::Io(error))
                if from == ConfigSource::Default && error.kind() == ErrorKind::NotFound =>
            {
                return Ok(ConfigLayer::Absent);
            }
            Err(ReadCappedError::Io(error)) => {
                return Err(ResolveError::ConfigUnreadable {
                    path,
                    from,
                    kind: error.kind(),
                });
            }
            Err(ReadCappedError::TooLarge) => {
                return Err(ResolveError::ConfigTooLarge { path, from });
            }
        };
        match ContextFile::parse(&text) {
            Ok(file) => Ok(ConfigLayer::Loaded(LoadedFile { path, file })),
            Err(error) => Err(ResolveError::InvalidConfig { path, error }),
        }
    }

    /// The context: `--context`, else `EVENTCTL_CONTEXT`, else the file's
    /// `current-context`, else none; an empty value counts as unset.
    fn selected_context(
        &self,
        flags: &Flags,
        file: &ConfigLayer,
    ) -> Result<ContextLayer, ResolveError> {
        let flag = flags.context.as_deref().filter(|name| !name.is_empty());
        let var = self.env.var(CONTEXT_VAR).filter(|name| !name.is_empty());
        let (name, selected_by) = match (flag, var, file.current_context()) {
            (Some(name), _, _) => (name, ContextSelection::Flag),
            (None, Some(name), _) => (name, ContextSelection::Var),
            (None, None, Some(name)) => (name, ContextSelection::CurrentContext),
            (None, None, None) => return Ok(ContextLayer::None),
        };
        file.select(name, selected_by)
    }

    /// `--broker`, else `EVENTCTL_BROKER`, else the context's `broker`; an
    /// empty value counts as unset.
    fn broker(
        &self,
        flags: &Flags,
        selected: &ContextLayer,
    ) -> Result<(BrokerEndpoint, SettingOrigin), ResolveError> {
        let flag = flags
            .broker
            .as_ref()
            .map(RawBrokerUrl::as_str)
            .filter(|url| !url.is_empty());
        let var = self.env.var(BROKER_VAR).filter(|url| !url.is_empty());
        let (origin, url) = match (flag, var, selected.broker()) {
            (Some(url), _, _) => (SettingOrigin::Flag(BROKER_FLAG), url),
            (None, Some(url), _) => (SettingOrigin::Var(BROKER_VAR), url),
            (None, None, Some((origin, url))) => (origin, url),
            (None, None, None) => return Err(ResolveError::NoBroker),
        };
        let endpoint = BrokerEndpoint::parse(url).map_err(|_| ResolveError::NotAnHttpUrl {
            origin: origin.clone(),
        })?;
        Ok((endpoint, origin))
    }

    /// `broker` under the selected context's `tls`, whichever source named the
    /// broker: the URL must be `https`, and the files must load as a bundle,
    /// so a broken setting ends the run before any request.
    fn broker_tls(
        broker: BrokerEndpoint,
        selected: &ContextLayer,
    ) -> Result<BrokerEndpoint, ResolveError> {
        let Some((context, tls)) = selected.tls() else {
            return Ok(broker);
        };
        if !broker.is_https() {
            return Err(ResolveError::TlsNeedsHttps {
                context: context.to_owned(),
                endpoint: broker,
            });
        }
        let spec = tls.bundle_spec();
        TlsBundle::load(TLS_BUNDLE, spec.clone()).map_err(|error| ResolveError::TlsUnloadable {
            context: context.to_owned(),
            reason: error.to_string(),
        })?;
        Ok(broker.with_tls(Some(spec)))
    }

    /// `--registry`, else `EVENTCTL_REGISTRY`, else the context's `registry`;
    /// an empty value counts as unset. `None` when no source names one.
    fn registry_setting(
        &self,
        flags: &Flags,
        selected: &ContextLayer,
    ) -> Result<(Option<BrokerEndpoint>, Option<SettingOrigin>), ResolveError> {
        let flag = flags
            .registry
            .as_ref()
            .map(RawBrokerUrl::as_str)
            .filter(|url| !url.is_empty());
        let var = self.env.var(REGISTRY_VAR).filter(|url| !url.is_empty());
        let (origin, url) = match (flag, var, selected.registry()) {
            (Some(url), _, _) => (SettingOrigin::Flag(REGISTRY_FLAG), url),
            (None, Some(url), _) => (SettingOrigin::Var(REGISTRY_VAR), url),
            (None, None, Some((origin, url))) => (origin, url),
            (None, None, None) => return Ok((None, None)),
        };
        let endpoint = BrokerEndpoint::parse(url).map_err(|_| ResolveError::NotAnHttpUrl {
            origin: origin.clone(),
        })?;
        Ok((Some(endpoint), Some(origin)))
    }

    /// `EVENTCTL_TOKEN` when set and not empty, else the context's `auth`,
    /// else `EVENTCTL_TOKEN` again so a missing credential names it.
    fn credential_source(&self, selected: &ContextLayer) -> (TokenSource, CredentialOrigin) {
        let env = TokenSource::Env(TOKEN_VAR.to_owned());
        if self
            .env
            .var(TOKEN_VAR)
            .is_some_and(|token| !token.is_empty())
        {
            return (env, CredentialOrigin::Env);
        }
        match (selected.name(), selected.token()) {
            (Some(name), Some(source)) => {
                (source.clone(), CredentialOrigin::Context(name.to_owned()))
            }
            _ => (env, CredentialOrigin::Env),
        }
    }

    /// A variable's value from the captured environment, or a token file's
    /// contents under the local-read cap.
    fn lookup(&self, source: &TokenSource) -> Result<Option<String>, SignInError> {
        match source {
            TokenSource::Env(name) => Ok(self.env.var(name).map(str::to_owned)),
            TokenSource::File(path) => read_capped(path).map(Some).map_err(|error| match error {
                ReadCappedError::Io(error) => SignInError::Unreadable {
                    origin: source.clone(),
                    kind: error.kind(),
                },
                ReadCappedError::TooLarge => SignInError::Oversize {
                    origin: source.clone(),
                },
            }),
        }
    }

    /// The variable pair when both are set, else the context's identity: its
    /// ids, or the token's JWT payload read with its claim names.
    fn identity(
        &self,
        selected: &ContextLayer,
        token: &str,
    ) -> Result<(Identity, IdentityOrigin), ResolveError> {
        if let (Some(subject), Some(tenant)) = (self.env.var(SUBJECT_VAR), self.env.var(TENANT_VAR))
        {
            return Ok((
                Identity::from_context(
                    Self::uuid(SettingOrigin::Var(SUBJECT_VAR), subject)?,
                    Self::uuid(SettingOrigin::Var(TENANT_VAR), tenant)?,
                ),
                IdentityOrigin::Env,
            ));
        }
        let Some((context, identity)) = selected.identity() else {
            return Err(ResolveError::NoIdentity);
        };
        match identity.names() {
            IdentityNames::Values { subject, tenant } => Ok((
                Identity::from_context(
                    Self::uuid(context.origin("identity.subject"), subject)?,
                    Self::uuid(context.origin("identity.tenant"), tenant)?,
                ),
                IdentityOrigin::Context(context.name.clone()),
            )),
            IdentityNames::Claims { subject, tenant } => {
                let claims = token_claims(token, subject, tenant).map_err(|error| match error {
                    TokenClaimsError::NotJwt => ResolveError::ClaimsNotJwt {
                        context: context.name.clone(),
                    },
                    TokenClaimsError::MissingClaim { claim } => ResolveError::ClaimsMissingClaim {
                        context: context.name.clone(),
                        claim,
                    },
                })?;
                Ok((
                    Identity::from_token_claims(claims),
                    IdentityOrigin::Context(context.name.clone()),
                ))
            }
        }
    }

    fn uuid(origin: SettingOrigin, value: &str) -> Result<Uuid, ResolveError> {
        Uuid::parse_str(value).map_err(|_| ResolveError::NotAUuid { origin })
    }
}

/// A parsed config file and where it was read from.
struct LoadedFile {
    path: PathBuf,
    file: ContextFile,
}

/// The config file, or none found.
enum ConfigLayer {
    Absent,
    Loaded(LoadedFile),
}

impl ConfigLayer {
    /// The file's `current-context`, if there is a file and it names one.
    fn current_context(&self) -> Option<&str> {
        match self {
            Self::Absent => None,
            Self::Loaded(loaded) => loaded.file.current_context(),
        }
    }

    /// The file's path, when there is one.
    fn path(&self) -> Option<&Path> {
        match self {
            Self::Absent => None,
            Self::Loaded(loaded) => Some(&loaded.path),
        }
    }

    /// The file's context `name`; an error names `selected_by` as what
    /// selected it.
    fn select(
        &self,
        name: &str,
        selected_by: ContextSelection,
    ) -> Result<ContextLayer, ResolveError> {
        let Self::Loaded(loaded) = self else {
            return Err(ResolveError::NoConfigFile {
                name: name.to_owned(),
                selected_by,
            });
        };
        match loaded.file.context(name) {
            Some(entry) => Ok(ContextLayer::Selected(SelectedContext {
                name: name.to_owned(),
                entry: entry
                    .clone()
                    .joined_to(loaded.path.parent().unwrap_or_else(|| Path::new(""))),
            })),
            None => Err(ResolveError::NoSuchContext {
                name: name.to_owned(),
                path: loaded.path.clone(),
                selected_by,
            }),
        }
    }
}

/// The selected context's settings, or none.
enum ContextLayer {
    None,
    Selected(SelectedContext),
}

impl ContextLayer {
    /// The selected context's name, when one is selected.
    fn name(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::Selected(context) => Some(&context.name),
        }
    }

    /// The context's broker URL, as written, and where it came from.
    fn broker(&self) -> Option<(SettingOrigin, &str)> {
        let Self::Selected(context) = self else {
            return None;
        };
        let url = context.entry.broker()?.as_str();
        Some((context.origin("broker"), url))
    }

    /// The context's registry URL, as written, and where it came from.
    fn registry(&self) -> Option<(SettingOrigin, &str)> {
        let Self::Selected(context) = self else {
            return None;
        };
        let url = context.entry.registry()?.as_str();
        Some((context.origin("registry"), url))
    }

    /// Where the context's token is read from.
    fn token(&self) -> Option<&TokenSource> {
        match self {
            Self::None => None,
            Self::Selected(context) => context.entry.token(),
        }
    }

    /// The context and its identity.
    fn identity(&self) -> Option<(&SelectedContext, &ContextIdentity)> {
        match self {
            Self::None => None,
            Self::Selected(context) => Some((context, context.entry.identity()?)),
        }
    }

    /// Whether the selected context allows a credential over `http://` to a
    /// host that is not loopback; with no selected context, `false`.
    fn allow_insecure_http(&self) -> bool {
        match self {
            Self::None => false,
            Self::Selected(context) => context.entry.allow_insecure_http(),
        }
    }

    /// The selected context's name and its TLS settings, when it gives any.
    fn tls(&self) -> Option<(&str, &ContextTls)> {
        match self {
            Self::None => None,
            Self::Selected(context) => Some((&context.name, context.entry.tls()?)),
        }
    }
}

/// The selected context and its name.
struct SelectedContext {
    name: String,
    entry: ContextEntry,
}

impl SelectedContext {
    fn origin(&self, key: &'static str) -> SettingOrigin {
        SettingOrigin::Context {
            key,
            context: self.name.clone(),
        }
    }
}

/// Where a setting's value came from, as an error names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingOrigin {
    /// A command-line flag, by name.
    Flag(&'static str),
    /// An environment variable, by name.
    Var(&'static str),
    /// A key of a context in the config file.
    Context { key: &'static str, context: String },
}

impl fmt::Display for SettingOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Flag(name) | Self::Var(name) => f.write_str(name),
            Self::Context { key, context } => write!(f, "{key} in context {context}"),
        }
    }
}

/// Whether the resolved credential came from the variable or the context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialOrigin {
    /// The `EVENTCTL_TOKEN` variable.
    Env,
    /// The selected context's `auth`, by context name.
    Context(String),
}

impl fmt::Display for CredentialOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Env => f.write_str(TOKEN_VAR),
            Self::Context(context) => write!(f, "auth in context {context}"),
        }
    }
}

/// Whether the resolved identity came from the variable pair or the context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityOrigin {
    /// The `EVENTCTL_IDENTITY_SUBJECT` and `EVENTCTL_IDENTITY_TENANT`
    /// variables.
    Env,
    /// The selected context's `identity`, by context name.
    Context(String),
}

impl fmt::Display for IdentityOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Env => write!(f, "{SUBJECT_VAR} and {TENANT_VAR}"),
            Self::Context(context) => write!(f, "identity in context {context}"),
        }
    }
}

/// Whether the output format came from the flag or the stdout default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputOrigin {
    /// The `-o` flag.
    Flag,
    /// The stdout default: a table on a terminal, JSON on a pipe.
    Default,
}

impl fmt::Display for OutputOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Flag => OUTPUT_FLAG,
            Self::Default => "default",
        })
    }
}

/// What named the config file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigSource {
    /// `--config`.
    Flag,
    /// `EVENTCTL_CONFIG`.
    Var,
    /// The default path in the user's config dir.
    Default,
}

impl fmt::Display for ConfigSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Flag => CONFIG_FLAG,
            Self::Var => CONFIG_VAR,
            Self::Default => "the default path",
        })
    }
}

/// What selected the context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextSelection {
    /// `--context`.
    Flag,
    /// `EVENTCTL_CONTEXT`.
    Var,
    /// The config file's `current-context`.
    CurrentContext,
    /// The `context use` verb.
    Use,
}

impl fmt::Display for ContextSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Flag => CONTEXT_FLAG,
            Self::Var => CONTEXT_VAR,
            Self::CurrentContext => "current-context",
            Self::Use => "context use",
        })
    }
}

/// Why the settings could not be resolved, or a `context` verb could not run
/// against the config file. No variant quotes a setting's value; a config
/// file path and a context name are not secrets.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResolveError {
    #[error("no broker: pass {BROKER_FLAG}, set {BROKER_VAR} or select a context with a broker")]
    NoBroker,
    #[error(
        "no registry: pass {REGISTRY_FLAG}, set {REGISTRY_VAR} or select a context with a registry"
    )]
    NoRegistry,
    #[error("invalid setting: {origin} must be an http or https URL")]
    NotAnHttpUrl { origin: SettingOrigin },
    #[error(transparent)]
    Credential(#[from] SignInError),
    #[error("no identity: set {SUBJECT_VAR} and {TENANT_VAR} or select a context with an identity")]
    NoIdentity,
    #[error("invalid setting: {origin} must be a UUID")]
    NotAUuid { origin: SettingOrigin },
    #[error("invalid setting: identity claims in context {context}: the token is not a JWT")]
    ClaimsNotJwt { context: String },
    #[error(
        "invalid setting: identity claims in context {context}: the token has no {claim} claim"
    )]
    ClaimsMissingClaim { context: String, claim: String },
    #[error("cannot read the config file {} (from {from}): {kind}", path.display())]
    ConfigUnreadable {
        path: PathBuf,
        from: ConfigSource,
        kind: ErrorKind,
    },
    #[error("cannot read the config file {} (from {from}): larger than the 1 MiB cap", path.display())]
    ConfigTooLarge { path: PathBuf, from: ConfigSource },
    #[error("invalid config file {}: {error}", path.display())]
    InvalidConfig {
        path: PathBuf,
        error: ContextFileError,
    },
    #[error("no context {name} in {} (selected by {selected_by})", path.display())]
    NoSuchContext {
        name: String,
        path: PathBuf,
        selected_by: ContextSelection,
    },
    #[error("{selected_by} selects {name} but no config file was found")]
    NoConfigFile {
        name: String,
        selected_by: ContextSelection,
    },
    #[error(
        "context set needs at least one of {BROKER_FLAG}, {AUTH_FLAG}, {IDENTITY_SUBJECT_FLAG}"
    )]
    SetNeedsSetting,
    #[error(
        "context {context}: auth needs exactly one non-empty {TOKEN_ENV_FLAG} or {TOKEN_FILE_FLAG}"
    )]
    SetTokenSource { context: String },
    #[error("invalid setting: {origin} cannot be resolved from the working directory: {kind}")]
    NotAPath {
        origin: SettingOrigin,
        kind: ErrorKind,
    },
    #[error("no config directory: pass {CONFIG_FLAG} or set {CONFIG_VAR}")]
    NoConfigDir,
    #[error("cannot write the config file {}: {kind}", path.display())]
    ConfigWrite { path: PathBuf, kind: ErrorKind },
    #[error(
        "cannot write the config file {} (from the context being saved): larger than the 1 MiB cap",
        path.display()
    )]
    ConfigWriteTooLarge { path: PathBuf },
    #[error("context show takes a context name or {CONTEXT_FLAG}, not both")]
    ShowContextTwice,
    #[error("invalid setting: {origin} is not valid UTF-8")]
    NotUtf8Path { origin: SettingOrigin },
    #[error(
        "refusing a clear-text credential to {endpoint}: set allow-insecure-http: true in the selected context, or use https"
    )]
    ClearTextCredential { endpoint: BrokerEndpoint },
    #[error("context {context} sets tls, so the broker must be an https URL, not {endpoint}")]
    TlsNeedsHttps {
        context: String,
        endpoint: BrokerEndpoint,
    },
    #[error("context {context}: tls: {reason}")]
    TlsUnloadable { context: String, reason: String },
    #[error(
        "invalid setting: --topic filters the broker view; drop --topic or use --source broker"
    )]
    TopicWithRegistrySource,
}

impl ResolveError {
    /// The exit code a run that failed to resolve ends with.
    #[must_use]
    pub const fn exit_code(&self) -> ExitCode {
        match self {
            Self::Credential(_) => ExitCode::UNAUTHENTICATED,
            Self::ConfigWrite { .. } => ExitCode::FAILURE,
            Self::ConfigWriteTooLarge { .. }
            | Self::NoBroker
            | Self::NoRegistry
            | Self::NotAnHttpUrl { .. }
            | Self::NoIdentity
            | Self::NotAUuid { .. }
            | Self::ClaimsNotJwt { .. }
            | Self::ClaimsMissingClaim { .. }
            | Self::ConfigUnreadable { .. }
            | Self::ConfigTooLarge { .. }
            | Self::InvalidConfig { .. }
            | Self::NoSuchContext { .. }
            | Self::NoConfigFile { .. }
            | Self::SetNeedsSetting
            | Self::SetTokenSource { .. }
            | Self::NotAPath { .. }
            | Self::NoConfigDir
            | Self::ShowContextTwice
            | Self::NotUtf8Path { .. }
            | Self::ClearTextCredential { .. }
            | Self::TlsNeedsHttps { .. }
            | Self::TlsUnloadable { .. }
            | Self::TopicWithRegistrySource => ExitCode::USAGE,
        }
    }
}

#[cfg(test)]
#[path = "resolve_tests.rs"]
mod tests;
