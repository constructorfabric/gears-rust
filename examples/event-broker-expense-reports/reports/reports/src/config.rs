//! The reports gear's configuration, `gears.reports.config`.
//!
//! The gear loads [`ConfigFile`] with `GearCtx::config_expanded`, which
//! expands the `${VAR}` references in the client secrets, and turns it into a
//! [`Config`] with `TryFrom`: a [`Config`] is always valid. Each refusal names
//! the key, and the list entry by index, never a secret.

use std::path::{Path, PathBuf};
use std::time::Duration;

use secrecy::SecretString;
use serde::Deserialize;
use toolkit_macros::ExpandVars;
use url::Url;
use uuid::Uuid;

use crate::validate;

/// The part the process plays. One image serves both; a deployment sets the
/// role with `APP__GEARS__REPORTS__CONFIG__ROLE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub enum Role {
    /// The user-facing role.
    Api,
    /// The role that works for the tenants in `worker_tenants`.
    Worker,
}

/// A `role` other than `api` or `worker`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("role must be `api` or `worker`")]
pub struct UnknownRole;

impl TryFrom<String> for Role {
    type Error = UnknownRole;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "api" => Ok(Self::Api),
            "worker" => Ok(Self::Worker),
            _ => Err(UnknownRole),
        }
    }
}

/// One tenant the worker role consumes for, with the client credentials its
/// tokens are issued to. `Debug` redacts the secret.
#[derive(Debug, Clone, Deserialize, ExpandVars)]
#[serde(deny_unknown_fields)]
pub struct WorkerTenant {
    tenant_id: Uuid,
    client_id: String,
    /// A `${VAR}` reference in the file, expanded at load.
    #[expand_vars]
    client_secret: SecretString,
}

impl WorkerTenant {
    /// The tenant the worker consumes for.
    #[must_use]
    pub fn tenant_id(&self) -> Uuid {
        self.tenant_id
    }

    /// The client its tokens are issued to.
    #[must_use]
    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// The client's secret.
    #[must_use]
    pub fn client_secret(&self) -> &SecretString {
        &self.client_secret
    }
}

/// `worker_token_issuer` as written in the file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerTokenIssuerFile {
    url: String,
    ca_certificate_paths: Vec<PathBuf>,
}

/// Where the worker role gets its tokens: the issuer's base URL, whose
/// discovery document names the token endpoint, and the CA bundles that
/// verify its certificate (empty when it has a publicly trusted one).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerTokenIssuer {
    url: Url,
    ca_certificate_paths: Vec<PathBuf>,
}

impl WorkerTokenIssuer {
    /// The issuer's base URL, always `https`.
    #[must_use]
    pub fn url(&self) -> &Url {
        &self.url
    }

    /// The CA bundles that verify the issuer's certificate.
    #[must_use]
    pub fn ca_certificate_paths(&self) -> &[PathBuf] {
        &self.ca_certificate_paths
    }
}

/// `sign_in` as written in the file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignInFile {
    url: String,
    realm: String,
    client_id: String,
}

/// The settings the page signs users in with. They name the identity
/// provider's base URL as a browser reaches it, the realm and the page's
/// client; the client is a public one, so no setting is a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInSettings {
    url: String,
    realm: String,
    client_id: String,
}

impl SignInSettings {
    /// The identity provider's base URL, always `https`, as written in the
    /// file.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The realm the page's users sign in to.
    #[must_use]
    pub fn realm(&self) -> &str {
        &self.realm
    }

    /// The page's public client.
    #[must_use]
    pub fn client_id(&self) -> &str {
        &self.client_id
    }
}

/// `gears.reports.config` as written in the file, before validation. Every
/// key but `feed_max_lifetime_secs` (240 when absent) is required in both
/// roles, `page_dir` too, which only the api role serves from; the api role
/// may list no worker tenants.
#[derive(Debug, Clone, Deserialize, ExpandVars)]
#[serde(deny_unknown_fields)]
pub struct ConfigFile {
    role: Role,
    broker_url: String,
    sign_in: SignInFile,
    #[expand_vars]
    worker_tenants: Vec<WorkerTenant>,
    worker_token_issuer: WorkerTokenIssuerFile,
    #[serde(default = "ConfigFile::default_feed_max_lifetime_secs")]
    feed_max_lifetime_secs: u32,
    page_dir: String,
}

impl ConfigFile {
    /// `feed_max_lifetime_secs` when the file does not set it. A deployment
    /// keeps the lifetime at most its realm's access-token lifespan less
    /// 30 s, so every broker call of a feed runs while the token the feed
    /// opened with is still valid.
    const DEFAULT_FEED_MAX_LIFETIME_SECS: u32 = 240;

    /// [`Self::DEFAULT_FEED_MAX_LIFETIME_SECS`], as serde's `default` takes it.
    fn default_feed_max_lifetime_secs() -> u32 {
        Self::DEFAULT_FEED_MAX_LIFETIME_SECS
    }
}

/// The validated configuration of the reports gear.
#[derive(Debug, Clone)]
pub struct Config {
    role: Role,
    broker_url: Url,
    sign_in: SignInSettings,
    worker_tenants: Vec<WorkerTenant>,
    worker_token_issuer: WorkerTokenIssuer,
    feed_max_lifetime: Duration,
    page_dir: PathBuf,
}

impl Config {
    /// The part this process plays.
    #[must_use]
    pub fn role(&self) -> Role {
        self.role
    }

    /// The event broker's base URL, `http` or `https`.
    #[must_use]
    pub fn broker_url(&self) -> &Url {
        &self.broker_url
    }

    /// The settings the page signs users in with.
    #[must_use]
    pub fn sign_in(&self) -> &SignInSettings {
        &self.sign_in
    }

    /// The tenants the worker role consumes for, each tenant once.
    #[must_use]
    pub fn worker_tenants(&self) -> &[WorkerTenant] {
        &self.worker_tenants
    }

    /// Where the worker role gets its tokens.
    #[must_use]
    pub fn worker_token_issuer(&self) -> &WorkerTokenIssuer {
        &self.worker_token_issuer
    }

    /// How long the api role serves one browser feed before it ends it, at
    /// least 1 s.
    #[must_use]
    pub fn feed_max_lifetime(&self) -> Duration {
        self.feed_max_lifetime
    }

    /// The directory the api role serves the page's two files from,
    /// `index.html` and `app.js`; never blank.
    #[must_use]
    pub fn page_dir(&self) -> &Path {
        &self.page_dir
    }
}

/// A configuration the gear refuses to start with.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("worker_tenants is empty: the worker role needs at least one tenant")]
    NoWorkerTenants,
    #[error("worker_tenants[{index}].tenant_id is the nil UUID, which names no tenant")]
    NilTenant { index: usize },
    #[error(
        "worker_tenants[{index}].tenant_id repeats worker_tenants[{first}].tenant_id: \
         a tenant has one entry"
    )]
    DuplicateTenant { index: usize, first: usize },
    #[error("worker_tenants[{index}].client_id is blank: the token issuer needs a client id")]
    BlankClientId { index: usize },
    #[error("worker_tenants[{index}].client_secret is empty")]
    EmptyClientSecret { index: usize },
    /// `config_expanded` fails on an unset variable before this check runs, and
    /// expands in one pass, so a `${` left after it comes from a reference the
    /// expansion does not recognise (for example `${1A}`) or from a value it
    /// substituted (a variable's value or a `:-` default); the one check cannot
    /// tell them apart.
    #[error(
        "worker_tenants[{index}].client_secret is refused: it holds `${{` after expansion, \
         from a reference the expansion does not recognise (such as `${{1A}}`) or from a \
         value it substituted"
    )]
    UnresolvedClientSecret { index: usize },
    #[error("worker_token_issuer.url must be an absolute https URL")]
    InsecureTokenIssuer,
    #[error("broker_url must be an absolute http or https URL")]
    InvalidBrokerUrl,
    #[error("sign_in.url must be an absolute https URL")]
    InsecureSignInUrl,
    #[error(
        "sign_in.url must have no surrounding spaces, user name or password: the sign-in route \
         answers it to every visitor"
    )]
    UnsafeSignInUrl,
    #[error("sign_in.realm is blank")]
    BlankSignInRealm,
    #[error("sign_in.client_id is blank")]
    BlankSignInClientId,
    #[error("feed_max_lifetime_secs must be at least 1")]
    ZeroFeedLifetime,
    #[error("page_dir is blank")]
    BlankPageDir,
}

impl TryFrom<ConfigFile> for Config {
    type Error = ConfigError;

    fn try_from(file: ConfigFile) -> Result<Self, Self::Error> {
        validate::worker_tenants(file.role, &file.worker_tenants)?;
        let worker_token_issuer = WorkerTokenIssuer {
            url: validate::worker_token_issuer_url(&file.worker_token_issuer.url)?,
            ca_certificate_paths: file.worker_token_issuer.ca_certificate_paths,
        };
        let SignInFile {
            url,
            realm,
            client_id,
        } = file.sign_in;
        validate::sign_in_url(&url)?;
        validate::sign_in_realm(&realm)?;
        validate::sign_in_client_id(&client_id)?;
        let feed_max_lifetime = validate::feed_max_lifetime_secs(file.feed_max_lifetime_secs)?;
        Ok(Self {
            role: file.role,
            broker_url: validate::broker_url(&file.broker_url)?,
            sign_in: SignInSettings {
                url,
                realm,
                client_id,
            },
            worker_tenants: file.worker_tenants,
            worker_token_issuer,
            feed_max_lifetime,
            page_dir: validate::page_dir(&file.page_dir)?,
        })
    }
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod config_tests;
