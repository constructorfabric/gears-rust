//! The reports gear's configuration, `gears.reports.config`.
//!
//! The gear loads [`ConfigFile`] with `GearCtx::config_expanded`, which
//! expands the `${VAR}` references in the client secrets, and turns it into a
//! [`Config`] with `TryFrom`: a [`Config`] is always valid. Each refusal names
//! the key, and the list entry by index, never a secret.

use std::path::PathBuf;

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

/// `gears.reports.config` as written in the file, before validation. Every
/// key is required in both roles; the api role may list no worker tenants.
#[derive(Debug, Clone, Deserialize, ExpandVars)]
#[serde(deny_unknown_fields)]
pub struct ConfigFile {
    role: Role,
    broker_url: String,
    #[expand_vars]
    worker_tenants: Vec<WorkerTenant>,
    worker_token_issuer: WorkerTokenIssuerFile,
}

/// The validated configuration of the reports gear.
#[derive(Debug, Clone)]
pub struct Config {
    role: Role,
    broker_url: Url,
    worker_tenants: Vec<WorkerTenant>,
    worker_token_issuer: WorkerTokenIssuer,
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
    /// expansion does not recognise (for example `${1A}`) or from the secret
    /// value itself. Both are refused: the two cannot be told apart.
    #[error(
        "worker_tenants[{index}].client_secret is refused: it holds `${{` after expansion, \
         from a reference the expansion does not recognise (such as `${{1A}}`) or from the \
         secret value itself"
    )]
    UnresolvedClientSecret { index: usize },
    #[error("worker_token_issuer.url must be an absolute https URL")]
    InsecureTokenIssuer,
    #[error("broker_url must be an absolute http or https URL")]
    InvalidBrokerUrl,
}

impl TryFrom<ConfigFile> for Config {
    type Error = ConfigError;

    fn try_from(file: ConfigFile) -> Result<Self, Self::Error> {
        validate::worker_tenants(file.role, &file.worker_tenants)?;
        let worker_token_issuer = WorkerTokenIssuer {
            url: validate::worker_token_issuer_url(&file.worker_token_issuer.url)?,
            ca_certificate_paths: file.worker_token_issuer.ca_certificate_paths,
        };
        Ok(Self {
            role: file.role,
            broker_url: validate::broker_url(&file.broker_url)?,
            worker_tenants: file.worker_tenants,
            worker_token_issuer,
        })
    }
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod config_tests;
