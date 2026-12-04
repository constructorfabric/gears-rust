//! `eventctl context ...`: the config file's contexts.

use std::io::Write as _;
use std::path::Path;

use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::cli::{AuthKind, ContextVerb, SetArgs};
use crate::context::{
    ConfigSource, ContextFile, ContextIdentity, ContextResolver, ContextSelection, ContextUpdate,
    Environment, Flags, MAX_LOCAL_READ_BYTES, ReadCappedError, ResolveError, SettingOrigin,
    read_capped,
};
use crate::exit::{CliError, StdoutWriteError};
use crate::output::{ContextListing, ShowReport};
use crate::signin::TokenSource;
use crate::transport::BrokerEndpoint;

const BROKER_FLAG: &str = "--broker";
const TOKEN_FILE_FLAG: &str = "--token-file";

/// The `context` commands, run against the config file the flags and the
/// environment name. `set`, `use` and `list` never resolve the settings, so
/// they work with no broker or credential; `show` resolves like any command.
#[derive(Debug, Clone)]
pub struct ContextCommand {
    resolver: ContextResolver,
}

impl ContextCommand {
    /// The commands for `env`.
    #[must_use]
    pub const fn new(env: Environment) -> Self {
        Self {
            resolver: ContextResolver::new(env),
        }
    }

    /// Runs one `context` verb, writing its result to `out`.
    ///
    /// # Errors
    ///
    /// [`CliError`] when the config file is missing, cannot be read or
    /// written, or is invalid, when a setting is refused, or when `out`
    /// cannot be written.
    pub async fn run(
        &self,
        verb: ContextVerb,
        flags: &Flags,
        out: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), CliError> {
        match verb {
            ContextVerb::Set(args) => self.set(&args, flags),
            ContextVerb::Use { name } => self.use_context(&name, flags),
            ContextVerb::List => self.list(flags, out).await,
            ContextVerb::Show { name } => {
                if name.is_some() && flags.context.is_some() {
                    return Err(ResolveError::ShowContextTwice.into());
                }
                let mut flags = flags.clone();
                if let Some(name) = name {
                    flags.context = Some(name);
                }
                self.show(&flags, out).await
            }
        }
    }

    /// `context set`: creates or updates one context from the flags.
    ///
    /// # Errors
    ///
    /// [`CliError::Resolve`] when no setting is named, a setting is invalid,
    /// or the config file cannot be read, parsed or written.
    fn set(&self, args: &SetArgs, flags: &Flags) -> Result<(), CliError> {
        if args.broker.is_none() && args.auth.is_none() && args.identity_subject.is_none() {
            return Err(ResolveError::SetNeedsSetting.into());
        }
        let update = Self::update(args)?;
        let (path, from) = self.resolver.config_path(flags)?;
        let mut file = Self::read_or_empty(&path, from)?;
        file.set_context(&args.name, update);
        Self::persist(&path, &file)?;
        Ok(())
    }

    /// `context use`: makes one context the file's `current-context`.
    ///
    /// # Errors
    ///
    /// [`CliError::Resolve`] when the file has no context `name`, or the
    /// config file cannot be read, parsed or written.
    fn use_context(&self, name: &str, flags: &Flags) -> Result<(), CliError> {
        let (path, from) = self.resolver.config_path(flags)?;
        let mut file = Self::read_or_empty(&path, from)?;
        if file.use_context(name).is_err() {
            return Err(ResolveError::NoSuchContext {
                name: name.to_owned(),
                path,
                selected_by: ContextSelection::Use,
            }
            .into());
        }
        Self::persist(&path, &file)?;
        Ok(())
    }

    /// `context list`: every context in the config file, with the current one
    /// marked; an empty list when there is no file.
    ///
    /// # Errors
    ///
    /// [`CliError::Resolve`] when the config file cannot be read or parsed;
    /// [`CliError::Render`] when the listing cannot be rendered; [`CliError::Output`]
    /// when `out` cannot be written.
    async fn list(
        &self,
        flags: &Flags,
        out: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), CliError> {
        let file = self.resolver.read(flags)?;
        let listing = match &file {
            Some((_, file)) => ContextListing::from(file),
            None => ContextListing::default(),
        };
        let format = flags.output.unwrap_or(self.resolver.default_output());
        let text = listing.render(format)?;
        Self::write(text, out).await
    }

    /// `context show`: the resolved settings and where each came from.
    ///
    /// # Errors
    ///
    /// [`CliError`] when the settings cannot be resolved like any command's,
    /// when the report cannot be rendered, or when `out` cannot be written.
    async fn show(
        &self,
        flags: &Flags,
        out: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), CliError> {
        let context = self.resolver.resolve(flags)?;
        let text = ShowReport::from(&context).render(context.output())?;
        Self::write(text, out).await
    }

    /// The settings one `context set` names: the broker as written after its
    /// URL is validated, the token's source, and the identity.
    fn update(args: &SetArgs) -> Result<ContextUpdate, CliError> {
        let mut update = ContextUpdate::default();
        if let Some(raw) = &args.broker {
            BrokerEndpoint::parse(raw.as_str()).map_err(|_| ResolveError::NotAnHttpUrl {
                origin: SettingOrigin::Flag(BROKER_FLAG),
            })?;
            update.broker = Some(raw.clone());
        }
        if let Some(token) = Self::token_source(args)? {
            update.token = Some(token);
        }
        if let Some(subject) = args.identity_subject {
            // clap requires the tenant with the subject, so this cannot miss.
            let Some(tenant) = args.identity_tenant else {
                return Err(ResolveError::SetNeedsSetting.into());
            };
            update.identity = Some(ContextIdentity::from_uuids(subject, tenant));
        }
        Ok(update)
    }

    /// The token source the flags name: a variable, or a file's path joined
    /// to the working directory. An empty value counts as absent, like in
    /// the file.
    fn token_source(args: &SetArgs) -> Result<Option<TokenSource>, CliError> {
        if args.auth != Some(AuthKind::StaticBearer) {
            return Ok(None);
        }
        let named = match (&args.token_flags.token_env, &args.token_flags.token_file) {
            (Some(name), None) if !name.is_empty() => Some(TokenSource::Env(name.clone())),
            (None, Some(file)) if !file.as_os_str().is_empty() => {
                let path = file.to_str().ok_or(ResolveError::NotUtf8Path {
                    origin: SettingOrigin::Flag(TOKEN_FILE_FLAG),
                })?;
                let joined = std::path::absolute(path).map_err(|error| ResolveError::NotAPath {
                    origin: SettingOrigin::Flag(TOKEN_FILE_FLAG),
                    kind: error.kind(),
                })?;
                Some(TokenSource::File(joined))
            }
            _ => None,
        };
        named.map(Some).ok_or_else(|| {
            ResolveError::SetTokenSource {
                context: args.name.clone(),
            }
            .into()
        })
    }

    /// The config file at `path`, or an empty file when it does not exist
    /// yet; a file that cannot be read, is over the local-read cap, or does
    /// not parse, is an error and is left unchanged.
    fn read_or_empty(path: &Path, from: ConfigSource) -> Result<ContextFile, CliError> {
        let text = match read_capped(path) {
            Ok(text) => text,
            Err(ReadCappedError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ContextFile::default());
            }
            Err(ReadCappedError::Io(error)) => {
                return Err(ResolveError::ConfigUnreadable {
                    path: path.to_owned(),
                    from,
                    kind: error.kind(),
                }
                .into());
            }
            Err(ReadCappedError::TooLarge) => {
                return Err(ResolveError::ConfigTooLarge {
                    path: path.to_owned(),
                    from,
                }
                .into());
            }
        };
        ContextFile::parse(&text).map_err(|error| {
            ResolveError::InvalidConfig {
                path: path.to_owned(),
                error,
            }
            .into()
        })
    }

    /// Writes `file` over `path`: the parent directories created, then a
    /// temp file in the file's directory, synced and renamed onto `path`, so
    /// a half-written file is never left behind and no temp file survives
    /// either outcome.
    ///
    /// # Errors
    ///
    /// [`ResolveError::ConfigWrite`] when any step fails, and
    /// [`ResolveError::ConfigWriteTooLarge`] when the serialized file is
    /// larger than the read cap: the write is refused and the old file is
    /// left standing.
    fn persist(path: &Path, file: &ContextFile) -> Result<(), ResolveError> {
        // Serializing into a string cannot fail: the target is memory and
        // every stored value is UTF-8 - a name, a URL, an identity, or a
        // path from the file's own text or from --token-file, which refuses
        // a non-UTF-8 value.
        let text = file.to_text().map_err(|_| ResolveError::ConfigWrite {
            path: path.to_owned(),
            kind: std::io::ErrorKind::Other,
        })?;
        // The next read refuses a config file over the same cap, so writing
        // one would leave the settings permanently unreadable.
        if text.len() as u64 > MAX_LOCAL_READ_BYTES {
            return Err(ResolveError::ConfigWriteTooLarge {
                path: path.to_owned(),
            });
        }
        let dir = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let write = |error: std::io::Error| ResolveError::ConfigWrite {
            path: path.to_owned(),
            kind: error.kind(),
        };
        std::fs::create_dir_all(dir).map_err(&write)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(&write)?;
        temp.write_all(text.as_bytes())
            .and_then(|()| temp.as_file().sync_all())
            .map_err(&write)?;
        temp.persist(path).map_err(|error| write(error.error))?;
        Ok(())
    }

    /// Writes `text` to `out` and flushes it.
    ///
    /// # Errors
    ///
    /// [`CliError::Output`] when `out` cannot be written or flushed.
    async fn write(text: String, out: &mut (impl AsyncWrite + Unpin)) -> Result<(), CliError> {
        out.write_all(text.as_bytes())
            .await
            .map_err(StdoutWriteError::new)?;
        out.flush().await.map_err(StdoutWriteError::new)?;
        Ok(())
    }
}
