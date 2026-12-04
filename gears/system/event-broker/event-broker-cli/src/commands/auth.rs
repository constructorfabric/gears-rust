//! `eventctl auth ...`: the principal of the run, and its token.

use chrono::SecondsFormat;
use secrecy::ExposeSecret;
use serde::Serialize;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::cli::AuthVerb;
use crate::context::{ContextResolver, Environment, Flags};
use crate::exit::{CliError, StdoutWriteError};
use crate::identity::{Identity, IdentitySource};
use crate::output::{OutputFormat, escape_del_and_c1};

/// What every `auth whoami` says about the identity: it is read locally and
/// never verified.
const VERIFICATION: &str = "read locally, not verified";

/// The `auth` commands, run against the resolved settings. Neither verb
/// builds a broker client: `auth token` prints the credential, `auth whoami`
/// reports the principal the credential's claims or the context names.
#[derive(Debug, Clone)]
pub struct AuthCommand {
    resolver: ContextResolver,
}

impl AuthCommand {
    /// The commands for `env`.
    #[must_use]
    pub const fn new(env: Environment) -> Self {
        Self {
            resolver: ContextResolver::new(env),
        }
    }

    /// Runs one `auth` verb, writing its result to `out`.
    ///
    /// # Errors
    ///
    /// [`CliError`] when a setting is missing or invalid, the report cannot
    /// be rendered, or `out` cannot be written.
    pub async fn run(
        &self,
        verb: AuthVerb,
        flags: &Flags,
        out: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), CliError> {
        match verb {
            AuthVerb::Token => self.token(flags, out).await,
            AuthVerb::Whoami => self.whoami(flags, out).await,
        }
    }

    /// `auth token`: the access token on stdout, and nothing else, whatever
    /// `-o` says.
    ///
    /// # Errors
    ///
    /// [`CliError::Resolve`] when there is no credential; [`CliError::Output`]
    /// when `out` cannot be written.
    async fn token(
        &self,
        flags: &Flags,
        out: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), CliError> {
        let token = self.resolver.resolve_token(flags)?;
        let mut text = token.credential().bearer().expose_secret().to_owned();
        text.push('\n');
        Self::write(text, out).await
    }

    /// `auth whoami`: the principal the token's claims or the context names.
    ///
    /// # Errors
    ///
    /// [`CliError`] when the settings or the identity cannot be resolved, the
    /// report cannot be rendered, or `out` cannot be written.
    async fn whoami(
        &self,
        flags: &Flags,
        out: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), CliError> {
        let whoami = self.resolver.resolve_whoami(flags)?;
        let text = WhoamiReport::from(whoami.identity()).render(whoami.output())?;
        Self::write(text, out).await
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

/// One `auth whoami` report: the principal, where its identity was read
/// from, and the note that nothing was verified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WhoamiReport {
    subject: String,
    tenant: String,
    source: WhoamiSource,
    verification: &'static str,
}

/// Where a whoami identity was read from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum WhoamiSource {
    /// The token's JWT payload, read locally with the context's claim names.
    TokenClaims {
        /// The token's `iss` claim.
        issuer: String,
        /// The token's `exp` claim, RFC 3339 UTC.
        expires_at: String,
    },
    /// The settings name the subject and tenant.
    Context,
}

impl From<&Identity> for WhoamiReport {
    fn from(identity: &Identity) -> Self {
        let source = match identity.source() {
            IdentitySource::TokenClaims { issuer, expires_at } => WhoamiSource::TokenClaims {
                issuer: issuer.clone(),
                expires_at: expires_at.to_rfc3339_opts(SecondsFormat::Secs, true),
            },
            IdentitySource::Context => WhoamiSource::Context,
        };
        Self {
            subject: identity.subject().to_string(),
            tenant: identity.tenant().to_string(),
            source,
            verification: VERIFICATION,
        }
    }
}

impl WhoamiReport {
    /// The report in `format`; every line ends with `\n`.
    ///
    /// # Errors
    ///
    /// A [`serde_json::Error`] only if the report cannot be serialized, a
    /// broken internal invariant: every field is a string.
    pub fn render(&self, format: OutputFormat) -> Result<String, serde_json::Error> {
        match format {
            OutputFormat::Json => {
                let mut text = escape_del_and_c1(&serde_json::to_string(self)?);
                text.push('\n');
                Ok(text)
            }
            OutputFormat::Table => Ok(self.table()),
        }
    }

    /// Columns `SUBJECT`, `TENANT`, `SOURCE`, one row.
    fn table(&self) -> String {
        let source = match &self.source {
            WhoamiSource::TokenClaims { issuer, .. } => {
                format!(
                    "token claims from {}, {VERIFICATION}",
                    issuer.escape_debug()
                )
            }
            WhoamiSource::Context => "context".to_owned(),
        };
        let rows = [[self.subject.as_str(), self.tenant.as_str(), source.as_str()]];
        let header = ["SUBJECT", "TENANT", "SOURCE"];
        let mut widths = header.map(|cell| cell.chars().count());
        for row in &rows {
            for (width, cell) in widths.iter_mut().zip(row) {
                *width = (*width).max(cell.chars().count());
            }
        }
        let mut text = String::new();
        for row in std::iter::once(&header).chain(rows.iter()) {
            for (index, (cell, width)) in row.iter().zip(widths).enumerate() {
                text.push_str(cell);
                if index + 1 < 3 {
                    let padding = width.saturating_sub(cell.chars().count()) + 2;
                    text.extend(std::iter::repeat_n(' ', padding));
                }
            }
            text.push('\n');
        }
        text
    }
}
