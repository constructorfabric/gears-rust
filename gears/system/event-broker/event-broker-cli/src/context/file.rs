//! The config file: named contexts, each a set of settings.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::signin::TokenSource;
use crate::transport::RawBrokerUrl;

/// The contexts a config file names, and the one it selects by default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextFile {
    current_context: Option<String>,
    contexts: BTreeMap<String, ContextEntry>,
}

/// The settings one context gives; each is optional.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextEntry {
    broker: Option<RawBrokerUrl>,
    registry: Option<RawBrokerUrl>,
    token: Option<TokenSource>,
    identity: Option<ContextIdentity>,
    allow_insecure_http: bool,
    // Boxed: most contexts set no `tls`.
    tls: Option<Box<ContextTls>>,
}

/// The TLS settings a context gives for its broker (the `tls` key): the CA
/// certificates that verify the broker, and the client certificate and key
/// the CLI presents, as PEM file paths. A relative path is joined to the
/// config file's directory when the settings are resolved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextTls {
    ca: Option<PathBuf>,
    certificate: Option<PathBuf>,
    private_key: Option<PathBuf>,
}

impl ContextTls {
    /// The PEM trust bundle, as written or joined.
    #[must_use]
    pub fn ca(&self) -> Option<&Path> {
        self.ca.as_deref()
    }

    /// The PEM client certificate chain, as written or joined.
    #[must_use]
    pub fn certificate(&self) -> Option<&Path> {
        self.certificate.as_deref()
    }

    /// The PEM private key of the client certificate, as written or joined.
    #[must_use]
    pub fn private_key(&self) -> Option<&Path> {
        self.private_key.as_deref()
    }

    /// The bundle these files make. The files are read once: a CLI run does
    /// not poll them for changes.
    #[must_use]
    pub fn bundle_spec(&self) -> toolkit_security::tls::TlsBundleSpec {
        toolkit_security::tls::TlsBundleSpec::new(
            self.certificate.clone(),
            self.private_key.clone(),
            self.ca.clone(),
        )
        .with_reload_interval(std::time::Duration::ZERO)
    }

    /// These settings with each relative path joined to `dir`.
    fn joined_to(self, dir: &Path) -> Self {
        let join = |path: Option<PathBuf>| path.map(|path| dir.join(path));
        Self {
            ca: join(self.ca),
            certificate: join(self.certificate),
            private_key: join(self.private_key),
        }
    }
}

/// The identity a context names: the subject and tenant ids themselves, or
/// the claim names the token's JWT payload is read with.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged, rename_all = "kebab-case")]
pub enum ContextIdentity {
    /// The subject and tenant ids, as written.
    Values(IdentityValues),
    /// The claim names to read the token's JWT payload with.
    Claims(IdentityClaims),
}

/// The subject and tenant ids a context names, as written; the resolver
/// parses them, so an error names the key and the context.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct IdentityValues {
    subject: String,
    tenant: String,
}

/// The claim names a context gives: the `claims` key of its identity.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct IdentityClaims {
    claims: ClaimNames,
}

/// The claim names a context's identity gives.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ClaimNames {
    subject: String,
    tenant: String,
}

/// What one context's identity names: the ids themselves, or the claim names
/// the token's JWT payload is read with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityNames<'a> {
    /// The subject and tenant ids, as written.
    Values { subject: &'a str, tenant: &'a str },
    /// The claim names to read the token's JWT payload with.
    Claims { subject: &'a str, tenant: &'a str },
}

/// A line and column in the config file, both from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileLocation {
    pub line: u64,
    pub column: u64,
}

/// Why a config file was refused. No variant quotes a value from the file;
/// the parser's own messages quote keys and values, so they are never shown.
/// A context name is shown, as the file's own key.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ContextFileError {
    #[error("{}invalid YAML or an unknown or misplaced key", LocationPrefix(*.location))]
    Invalid { location: Option<FileLocation> },
    #[error("context {context}: auth needs exactly one non-empty token-env or token-file")]
    NotOneTokenSource { context: String },
    #[error("context {context}: identity claims need a subject claim name and a tenant claim name")]
    IdentityClaimsUnnamed { context: String },
    #[error(
        "context {context}: tls needs a ca, a certificate with its private-key, or both; \
         certificate and private-key go together"
    )]
    TlsIncomplete { context: String },
    #[error("context {name} is not in the file")]
    UnknownContext { name: String },
}

/// `<line>:<column>: `, or nothing when the parser gave no location.
struct LocationPrefix(Option<FileLocation>);

impl fmt::Display for LocationPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(FileLocation { line, column }) => write!(f, "{line}:{column}: "),
            None => Ok(()),
        }
    }
}

/// The settings one `context set` gives: a setting is `None` when its flag
/// was not given, and the context keeps its value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextUpdate {
    pub broker: Option<RawBrokerUrl>,
    pub token: Option<TokenSource>,
    pub identity: Option<ContextIdentity>,
}

impl ContextFile {
    /// Parses `text`, the contents of a config file. A key the format does
    /// not define, or a key given twice, is an error. A `token-file` is kept
    /// as written, relative or not, and joined to the file's directory when
    /// the settings are resolved.
    ///
    /// # Errors
    ///
    /// [`ContextFileError`] when `text` is not a valid config file.
    pub fn parse(text: &str) -> Result<Self, ContextFileError> {
        let options = serde_saphyr::options! {
            duplicate_keys: serde_saphyr::DuplicateKeyPolicy::Error,
        };
        let document: FileDocument =
            serde_saphyr::from_str_with_options(text, options).map_err(|error| {
                ContextFileError::Invalid {
                    location: error.location().map(|at| FileLocation {
                        line: at.line(),
                        column: at.column(),
                    }),
                }
            })?;
        let contexts = document
            .contexts
            .into_iter()
            .map(|(name, context)| context.into_entry(&name).map(|entry| (name, entry)))
            .collect::<Result<_, ContextFileError>>()?;
        Ok(Self {
            current_context: document.current_context,
            contexts,
        })
    }

    /// The context the file selects when nothing else does.
    #[must_use]
    pub fn current_context(&self) -> Option<&str> {
        self.current_context.as_deref()
    }

    /// The context named `name`, if the file has one.
    #[must_use]
    pub fn context(&self, name: &str) -> Option<&ContextEntry> {
        self.contexts.get(name)
    }

    /// The file's contexts, in name order.
    pub fn contexts(&self) -> impl Iterator<Item = (&str, &ContextEntry)> {
        self.contexts
            .iter()
            .map(|(name, entry)| (name.as_str(), entry))
    }

    /// The file's YAML text: the keys in declaration order, the contexts in
    /// name order, and an absent key left out.
    ///
    /// # Errors
    ///
    /// [`serde_saphyr::SerializeError`] only if the serializer refuses the
    /// document, a broken internal invariant: every field is a string, a
    /// name or an absent key, and every path is valid UTF-8 - a token file
    /// comes from the file's own UTF-8 text or from `--token-file`, which
    /// refuses a non-UTF-8 value.
    pub fn to_text(&self) -> Result<String, serde_saphyr::SerializeError> {
        // The options struct is non-exhaustive, so it is built from its
        // default and mutated.
        let mut options = serde_saphyr::SerializerOptions::default();
        // A long `token-file` path stays on one line.
        options.prefer_block_scalars = false;
        serde_saphyr::to_string_with_options(&FileDocumentOut::from(self), options)
    }

    /// Applies `update` to the context `name`, creating it when the file does
    /// not have it yet. Each setting `update` gives replaces the context's;
    /// the others keep their values. `current-context` is left as it is.
    pub fn set_context(&mut self, name: &str, update: ContextUpdate) {
        let entry = self.contexts.entry(name.to_owned()).or_default();
        if let Some(broker) = update.broker {
            entry.broker = Some(broker);
        }
        if let Some(token) = update.token {
            entry.token = Some(token);
        }
        if let Some(identity) = update.identity {
            entry.identity = Some(identity);
        }
    }

    /// Selects `name` as the file's `current-context`.
    ///
    /// # Errors
    ///
    /// [`ContextFileError::UnknownContext`] when the file has no context
    /// `name`.
    pub fn use_context(&mut self, name: &str) -> Result<(), ContextFileError> {
        if !self.contexts.contains_key(name) {
            return Err(ContextFileError::UnknownContext {
                name: name.to_owned(),
            });
        }
        self.current_context = Some(name.to_owned());
        Ok(())
    }
}

impl ContextEntry {
    /// The broker URL, as written.
    #[must_use]
    pub const fn broker(&self) -> Option<&RawBrokerUrl> {
        self.broker.as_ref()
    }

    /// The types registry's base URL, as written.
    #[must_use]
    pub const fn registry(&self) -> Option<&RawBrokerUrl> {
        self.registry.as_ref()
    }

    /// Where the static bearer token is read from, as written.
    #[must_use]
    pub const fn token(&self) -> Option<&TokenSource> {
        self.token.as_ref()
    }

    /// The context's identity.
    #[must_use]
    pub const fn identity(&self) -> Option<&ContextIdentity> {
        self.identity.as_ref()
    }

    /// Whether the context allows a credential over `http://` to a host that
    /// is not loopback; the key's absence means `false`.
    #[must_use]
    pub const fn allow_insecure_http(&self) -> bool {
        self.allow_insecure_http
    }

    /// The context's TLS settings for its broker, when it gives any.
    #[must_use]
    pub fn tls(&self) -> Option<&ContextTls> {
        self.tls.as_deref()
    }

    /// This entry with the token's file and the TLS files joined to `dir`; an
    /// absolute path is left as it is.
    pub(super) fn joined_to(self, dir: &Path) -> Self {
        Self {
            token: self.token.map(|token| match token {
                TokenSource::File(path) => TokenSource::File(dir.join(path)),
                other @ TokenSource::Env(_) => other,
            }),
            tls: self.tls.map(|tls| Box::new(tls.joined_to(dir))),
            ..self
        }
    }
}

impl ContextIdentity {
    /// An identity whose ids are `subject` and `tenant` in their canonical
    /// form.
    #[must_use]
    pub fn from_uuids(subject: Uuid, tenant: Uuid) -> Self {
        Self::Values(IdentityValues {
            subject: subject.to_string(),
            tenant: tenant.to_string(),
        })
    }

    /// What this identity names: the ids themselves, or the claim names the
    /// token's JWT payload is read with.
    #[must_use]
    pub fn names(&self) -> IdentityNames<'_> {
        match self {
            Self::Values(values) => IdentityNames::Values {
                subject: &values.subject,
                tenant: &values.tenant,
            },
            Self::Claims(claims) => IdentityNames::Claims {
                subject: &claims.claims.subject,
                tenant: &claims.claims.tenant,
            },
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct FileDocument {
    current_context: Option<String>,
    #[serde(default)]
    contexts: BTreeMap<String, ContextDocument>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct ContextDocument {
    broker: Option<RawBrokerUrl>,
    registry: Option<RawBrokerUrl>,
    auth: Option<AuthDocument>,
    identity: Option<ContextIdentity>,
    #[serde(default)]
    allow_insecure_http: bool,
    tls: Option<TlsDocument>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct TlsDocument {
    ca: Option<PathBuf>,
    certificate: Option<PathBuf>,
    private_key: Option<PathBuf>,
}

impl TlsDocument {
    /// An empty path counts as absent. A `ca`, a `certificate` with its
    /// `private-key`, or both; never one half of the identity.
    fn into_tls(self, context: &str) -> Result<ContextTls, ContextFileError> {
        let given = |path: Option<PathBuf>| path.filter(|path| !path.as_os_str().is_empty());
        let tls = ContextTls {
            ca: given(self.ca),
            certificate: given(self.certificate),
            private_key: given(self.private_key),
        };
        let identity_halves = tls.certificate.is_some() == tls.private_key.is_some();
        if !identity_halves || (tls.ca.is_none() && tls.certificate.is_none()) {
            return Err(ContextFileError::TlsIncomplete {
                context: context.to_owned(),
            });
        }
        Ok(tls)
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", deny_unknown_fields, rename_all = "kebab-case")]
enum AuthDocument {
    StaticBearer(StaticBearerDocument),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct StaticBearerDocument {
    token_env: Option<String>,
    token_file: Option<PathBuf>,
}

impl ContextDocument {
    fn into_entry(self, name: &str) -> Result<ContextEntry, ContextFileError> {
        let token = match self.auth {
            None => None,
            Some(AuthDocument::StaticBearer(bearer)) => Some(bearer.into_source(name)?),
        };
        if let Some(ContextIdentity::Claims(claims)) = &self.identity
            && (claims.claims.subject.is_empty() || claims.claims.tenant.is_empty())
        {
            return Err(ContextFileError::IdentityClaimsUnnamed {
                context: name.to_owned(),
            });
        }
        let tls = self
            .tls
            .map(|tls| tls.into_tls(name).map(Box::new))
            .transpose()?;
        Ok(ContextEntry {
            broker: self.broker,
            registry: self.registry,
            token,
            identity: self.identity,
            allow_insecure_http: self.allow_insecure_http,
            tls,
        })
    }
}

impl StaticBearerDocument {
    /// An empty `token-env` or `token-file` counts as absent.
    fn into_source(self, context: &str) -> Result<TokenSource, ContextFileError> {
        let env = self.token_env.filter(|name| !name.is_empty());
        let file = self.token_file.filter(|file| !file.as_os_str().is_empty());
        match (env, file) {
            (Some(name), None) => Ok(TokenSource::Env(name)),
            (None, Some(file)) => Ok(TokenSource::File(file)),
            (Some(_), Some(_)) | (None, None) => Err(ContextFileError::NotOneTokenSource {
                context: context.to_owned(),
            }),
        }
    }
}

/// The file's document as it is written: the keys in declaration order, an
/// absent key left out.
#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct FileDocumentOut<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    current_context: Option<&'a str>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    contexts: BTreeMap<&'a str, ContextDocumentOut<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct ContextDocumentOut<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    broker: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    registry: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auth: Option<AuthDocumentOut<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    identity: Option<&'a ContextIdentity>,
    // Written only when true, so a file without the key round-trips as it
    // was: absent means false.
    #[serde(skip_serializing_if = "Option::is_none")]
    allow_insecure_http: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tls: Option<TlsDocumentOut<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct TlsDocumentOut<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    ca: Option<&'a Path>,
    #[serde(skip_serializing_if = "Option::is_none")]
    certificate: Option<&'a Path>,
    #[serde(skip_serializing_if = "Option::is_none")]
    private_key: Option<&'a Path>,
}

impl<'a> From<&'a ContextTls> for TlsDocumentOut<'a> {
    fn from(tls: &'a ContextTls) -> Self {
        Self {
            ca: tls.ca(),
            certificate: tls.certificate(),
            private_key: tls.private_key(),
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
enum AuthDocumentOut<'a> {
    StaticBearer(StaticBearerDocumentOut<'a>),
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct StaticBearerDocumentOut<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    token_env: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_file: Option<&'a Path>,
}

impl<'a> From<&'a ContextFile> for FileDocumentOut<'a> {
    fn from(file: &'a ContextFile) -> Self {
        Self {
            current_context: file.current_context.as_deref(),
            contexts: file
                .contexts
                .iter()
                .map(|(name, entry)| (name.as_str(), ContextDocumentOut::from(entry)))
                .collect(),
        }
    }
}

impl<'a> From<&'a ContextEntry> for ContextDocumentOut<'a> {
    fn from(entry: &'a ContextEntry) -> Self {
        Self {
            broker: entry.broker.as_ref().map(RawBrokerUrl::as_str),
            registry: entry.registry.as_ref().map(RawBrokerUrl::as_str),
            auth: entry.token.as_ref().map(AuthDocumentOut::from),
            identity: entry.identity.as_ref(),
            allow_insecure_http: entry.allow_insecure_http.then_some(true),
            tls: entry.tls().map(TlsDocumentOut::from),
        }
    }
}

impl<'a> From<&'a TokenSource> for AuthDocumentOut<'a> {
    fn from(token: &'a TokenSource) -> Self {
        Self::StaticBearer(StaticBearerDocumentOut::from(token))
    }
}

impl<'a> From<&'a TokenSource> for StaticBearerDocumentOut<'a> {
    fn from(token: &'a TokenSource) -> Self {
        match token {
            TokenSource::Env(name) => Self {
                token_env: Some(name),
                token_file: None,
            },
            TokenSource::File(path) => Self {
                token_env: None,
                token_file: Some(path.as_path()),
            },
        }
    }
}

#[cfg(test)]
#[path = "file_tests.rs"]
mod tests;
