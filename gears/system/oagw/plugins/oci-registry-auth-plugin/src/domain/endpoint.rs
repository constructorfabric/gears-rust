//! Where a token request may go.

use std::collections::{HashMap, HashSet};

use oagw_sdk::plugin::{ConfigViolation, CredentialKey};
use toolkit_macros::domain_model;
use url::Url;

/// `auth.config` key of the registry user name's reference.
pub const USERNAME: CredentialKey = CredentialKey::new("auth.config.username_ref");
/// `auth.config` key of the password's reference.
pub const PASSWORD: CredentialKey = CredentialKey::new("auth.config.password_ref");

const TOKEN_ENDPOINT_KEY: &str = "token_endpoint";
const TOKEN_ENDPOINT_FIELD: &str = "auth.config.token_endpoint";
const SERVICE_KEY: &str = "service";
const SERVICE_FIELD: &str = "auth.config.service";

/// The token hosts the operator allows, as host and port.
#[domain_model]
pub struct TokenHosts(HashSet<(String, u16)>);

impl TokenHosts {
    /// Parse the allowlist: each entry is `host` (port 443) or `host:port`.
    ///
    /// # Errors
    /// An entry that is anything else.
    pub fn parse(entries: &[String]) -> anyhow::Result<Self> {
        entries
            .iter()
            .map(|entry| {
                // The URL parser normalizes the host as it does an endpoint's.
                let host = Url::parse(&format!("https://{entry}"))
                    .ok()
                    .filter(|url| {
                        is_bare(url) && url.path() == "/" && !entry.contains(['/', '\\', '@', '*'])
                    })
                    .and_then(|url| host_and_port(&url));
                host.ok_or_else(|| {
                    anyhow::anyhow!(
                        "allowed_token_hosts: '{entry}' is not a host or host:port \
                         (no scheme, path or wildcard)"
                    )
                })
            })
            .collect::<anyhow::Result<_>>()
            .map(Self)
    }

    fn allows(&self, url: &Url) -> bool {
        host_and_port(url).is_some_and(|host| self.0.contains(&host))
    }
}

/// A trailing dot names the same host, so it is not kept.
fn host_and_port(url: &Url) -> Option<(String, u16)> {
    let host = url.host_str()?;
    let host = host.strip_suffix('.').unwrap_or(host);
    (!host.is_empty()).then_some((host.to_owned(), url.port_or_known_default()?))
}

/// Whether `url` has no user info, query or fragment.
fn is_bare(url: &Url) -> bool {
    url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

/// An upstream's `auth.config`, checked.
#[domain_model]
#[derive(Debug)]
pub struct ExchangeConfig<'a> {
    /// The token endpoint, on an allowed host.
    pub endpoint: Url,
    /// The `service` parameter of the token request.
    pub service: Option<&'a str>,
}

impl<'a> ExchangeConfig<'a> {
    /// Check `config` against the operator's `hosts`. A write runs it, and
    /// each request again: a stored config may predate the allowlist.
    pub fn parse(
        config: &'a HashMap<String, String>,
        hosts: &TokenHosts,
    ) -> Result<Self, ConfigViolation> {
        let endpoint = config
            .get(TOKEN_ENDPOINT_KEY)
            .ok_or(ConfigViolation::new(TOKEN_ENDPOINT_FIELD, "is required"))?;
        let endpoint = Url::parse(endpoint)
            .map_err(|_| ConfigViolation::new(TOKEN_ENDPOINT_FIELD, "is not an absolute URL"))?;
        if endpoint.scheme() != "https" {
            return Err(ConfigViolation::new(TOKEN_ENDPOINT_FIELD, "must use https"));
        }
        if !is_bare(&endpoint) {
            return Err(ConfigViolation::new(
                TOKEN_ENDPOINT_FIELD,
                "must not have user info, a query or a fragment",
            ));
        }
        if !hosts.allows(&endpoint) {
            return Err(ConfigViolation::new(
                TOKEN_ENDPOINT_FIELD,
                "names a host that is not in the gear's allowed_token_hosts",
            ));
        }
        let service = config.get(SERVICE_KEY).map(String::as_str);
        if service.is_some_and(|s| s.is_empty() || s.chars().any(char::is_control)) {
            return Err(ConfigViolation::new(
                SERVICE_FIELD,
                "must not be empty or contain control characters",
            ));
        }
        for (key, violation) in [
            (
                USERNAME,
                ConfigViolation::new(USERNAME.field(), "is required"),
            ),
            (
                PASSWORD,
                ConfigViolation::new(PASSWORD.field(), "is required"),
            ),
        ] {
            if !config.contains_key(key.key()) {
                return Err(violation);
            }
        }
        Ok(Self { endpoint, service })
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "endpoint_tests.rs"]
mod tests;
