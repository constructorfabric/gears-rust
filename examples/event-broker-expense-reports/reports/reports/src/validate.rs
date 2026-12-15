//! The checks behind `Config::try_from`, one per configuration key.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use secrecy::{ExposeSecret, SecretString};
use url::Url;
use uuid::Uuid;

use crate::config::{ConfigError, Role, WorkerTenant};

/// `worker_tenants`: not empty in the worker role, then each entry in order.
///
/// # Errors
///
/// `NoWorkerTenants`, `DuplicateTenant`, or the first refusal of an entry's
/// own checks below.
pub fn worker_tenants(role: Role, tenants: &[WorkerTenant]) -> Result<(), ConfigError> {
    if role == Role::Worker && tenants.is_empty() {
        return Err(ConfigError::NoWorkerTenants);
    }
    let mut seen = BTreeMap::new();
    for (index, tenant) in tenants.iter().enumerate() {
        tenant_id(index, tenant.tenant_id())?;
        if let Some(first) = seen.insert(tenant.tenant_id(), index) {
            return Err(ConfigError::DuplicateTenant { index, first });
        }
        client_id(index, tenant.client_id())?;
        client_secret(index, tenant.client_secret())?;
    }
    Ok(())
}

/// `worker_tenants[index].tenant_id`: never the nil UUID.
///
/// # Errors
///
/// `NilTenant` for the nil UUID.
pub fn tenant_id(index: usize, tenant_id: Uuid) -> Result<(), ConfigError> {
    if tenant_id.is_nil() {
        return Err(ConfigError::NilTenant { index });
    }
    Ok(())
}

/// `worker_tenants[index].client_id`: not blank.
///
/// # Errors
///
/// `BlankClientId` for an empty or whitespace-only id.
pub fn client_id(index: usize, client_id: &str) -> Result<(), ConfigError> {
    if client_id.trim().is_empty() {
        return Err(ConfigError::BlankClientId { index });
    }
    Ok(())
}

/// `worker_tenants[index].client_secret`, after expansion: not empty, and no
/// `${` left.
///
/// # Errors
///
/// `EmptyClientSecret`, or `UnresolvedClientSecret` when it holds `${`.
pub fn client_secret(index: usize, secret: &SecretString) -> Result<(), ConfigError> {
    let secret = secret.expose_secret();
    if secret.is_empty() {
        return Err(ConfigError::EmptyClientSecret { index });
    }
    if secret.contains("${") {
        return Err(ConfigError::UnresolvedClientSecret { index });
    }
    Ok(())
}

/// `worker_token_issuer.url`: an absolute `https` URL.
///
/// # Errors
///
/// `InsecureTokenIssuer` when it does not parse as an absolute URL, or its
/// scheme is not `https`.
pub fn worker_token_issuer_url(url: &str) -> Result<Url, ConfigError> {
    let url = Url::parse(url).map_err(|_| ConfigError::InsecureTokenIssuer)?;
    if url.scheme() != "https" {
        return Err(ConfigError::InsecureTokenIssuer);
    }
    Ok(url)
}

/// `broker_url`: an absolute `http` or `https` URL.
///
/// # Errors
///
/// `InvalidBrokerUrl` when it does not parse as an absolute URL, or its
/// scheme is neither `http` nor `https`.
pub fn broker_url(url: &str) -> Result<Url, ConfigError> {
    let url = Url::parse(url).map_err(|_| ConfigError::InvalidBrokerUrl)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ConfigError::InvalidBrokerUrl);
    }
    Ok(url)
}

/// `sign_in.url`: an absolute `https` URL with no surrounding spaces, user
/// name or password. The sign-in route answers it as written to every
/// visitor, so the parsed form is not kept, and the text is checked as well
/// as the parsed form: parsing trims surrounding spaces.
///
/// # Errors
///
/// `InsecureSignInUrl` when it does not parse as an absolute URL, or its
/// scheme is not `https`. `UnsafeSignInUrl` when it has surrounding spaces,
/// a user name or a password.
pub fn sign_in_url(url: &str) -> Result<(), ConfigError> {
    let parsed = Url::parse(url).map_err(|_| ConfigError::InsecureSignInUrl)?;
    if parsed.scheme() != "https" {
        return Err(ConfigError::InsecureSignInUrl);
    }
    if url != url.trim() || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ConfigError::UnsafeSignInUrl);
    }
    Ok(())
}

/// `sign_in.realm`: not blank.
///
/// # Errors
///
/// `BlankSignInRealm` for an empty or whitespace-only realm.
pub fn sign_in_realm(realm: &str) -> Result<(), ConfigError> {
    if realm.trim().is_empty() {
        return Err(ConfigError::BlankSignInRealm);
    }
    Ok(())
}

/// `sign_in.client_id`: not blank.
///
/// # Errors
///
/// `BlankSignInClientId` for an empty or whitespace-only client id.
pub fn sign_in_client_id(client_id: &str) -> Result<(), ConfigError> {
    if client_id.trim().is_empty() {
        return Err(ConfigError::BlankSignInClientId);
    }
    Ok(())
}

/// `feed_max_lifetime_secs`: at least 1, as a duration. A lifetime of 0 would
/// end every feed as it opens.
///
/// # Errors
///
/// `ZeroFeedLifetime` for 0.
pub fn feed_max_lifetime_secs(secs: u32) -> Result<Duration, ConfigError> {
    if secs == 0 {
        return Err(ConfigError::ZeroFeedLifetime);
    }
    Ok(Duration::from_secs(u64::from(secs)))
}

/// `page_dir`: not blank.
///
/// # Errors
///
/// `BlankPageDir` for an empty or whitespace-only path.
pub fn page_dir(page_dir: &str) -> Result<PathBuf, ConfigError> {
    if page_dir.trim().is_empty() {
        return Err(ConfigError::BlankPageDir);
    }
    Ok(PathBuf::from(page_dir))
}
