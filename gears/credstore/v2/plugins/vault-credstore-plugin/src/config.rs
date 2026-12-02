// Created: 2026-09-23 by Constructor Tech
// Updated: 2026-10-06 by Constructor Tech
//! Configuration for the Vault / `OpenBao` credential backend.
//!
//! The plugin authenticates with a Vault token only. The token comes from the
//! `token` key (a `${VAR}` placeholder is expanded from the process
//! environment when the configuration is loaded) and is never re-read: it is
//! not replaced at run time, so a new token is deployed by replacing the
//! secret that holds it and restarting the process. See
//! [`VaultCredStorePluginConfig::validate`] for the rules enforced before the
//! plugin starts.
use anyhow::ensure;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;

/// TLS settings of the connection to Vault. The files are PEM and are read
/// when the plugin starts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
// The `*_file` suffix is part of the documented configuration keys.
#[allow(clippy::struct_field_names)]
pub struct VaultTlsConfig {
    /// A CA bundle trusted in addition to the platform trust roots.
    pub ca_file: Option<String>,

    /// Client certificate chain (leaf first) for mutual TLS. Set together
    /// with `client_key_file`.
    pub client_cert_file: Option<String>,

    /// Private key of the client certificate. Set together with
    /// `client_cert_file`.
    pub client_key_file: Option<String>,
}

/// Whether `address` names a loopback host: `localhost`, an address of
/// `127.0.0.0/8` or `::1`. An address that does not parse is not loopback.
#[must_use]
pub fn is_loopback_address(address: &str) -> bool {
    let Ok(uri) = address.parse::<http::Uri>() else {
        return false;
    };
    let Some(host) = uri.host() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Plugin configuration.
#[derive(Debug, Clone, Deserialize, toolkit_macros::ExpandVars)]
#[serde(default, deny_unknown_fields)]
pub struct VaultCredStorePluginConfig {
    /// Vendor name for GTS instance registration.
    pub vendor: String,

    /// Plugin priority (lower = higher priority).
    pub priority: i16,

    /// Base URL of the Vault / `OpenBao` server, e.g. `https://vault.internal:8200`.
    /// `https://` is accepted for any host; `http://` only for a loopback
    /// host (`localhost`, `127.0.0.0/8`, `::1`), such as a Vault Agent on the
    /// same machine or a dev server. The default is `http://127.0.0.1:8200`.
    pub address: String,

    /// Vault token. Required. Supports `${VAR}` expansion from the process
    /// environment (in production `"${VAULT_TOKEN}"`, filled from a
    /// Kubernetes Secret); never logged (its `Debug` is redacted). It is read
    /// once at startup and not replaced at run time.
    #[expand_vars]
    pub token: Option<SecretString>,

    /// KV v2 secrets-engine mount point.
    pub mount: String,

    /// Path segment under the mount that all credstore values are written
    /// under, so the plugin never collides with unrelated secrets sharing
    /// the same mount.
    pub path_prefix: String,

    /// Optional Vault Enterprise / `OpenBao` namespace, sent as
    /// `X-Vault-Namespace` when set.
    pub namespace: Option<String>,

    /// HTTP timeout, in seconds, applied once to the response headers and once more
    /// to reading the body, so one call takes at most twice this.
    pub timeout_secs: u64,

    /// TLS settings for an `https://` address: a private CA, a client
    /// certificate. Absent means the platform trust roots only.
    pub tls: Option<VaultTlsConfig>,
}

impl Default for VaultCredStorePluginConfig {
    fn default() -> Self {
        Self {
            vendor: "openbao".to_owned(),
            priority: 100,
            address: "http://127.0.0.1:8200".to_owned(),
            token: None,
            mount: "secret".to_owned(),
            path_prefix: "credstore".to_owned(),
            namespace: None,
            timeout_secs: 5,
            tls: None,
        }
    }
}

impl VaultCredStorePluginConfig {
    /// Checks the configuration without touching the network.
    ///
    /// * `token` is set and is not empty (whitespace around it is ignored);
    /// * `address` is a non-empty `https://` URL, or an `http://` URL of a
    ///   loopback host, with no user info (`user:password@`);
    /// * `tls`, when set, is used with an `https://` address only; its
    ///   `client_cert_file` and `client_key_file` are set together and the
    ///   paths are not blank;
    /// * `mount` and `path_prefix` are non-empty `/`-separated paths with no
    ///   leading or trailing slash, no empty segment and no whitespace, `?`
    ///   or `#`;
    /// * `namespace`, when set, is not blank;
    /// * `timeout_secs` is positive.
    ///
    /// # Errors
    /// An error naming the offending key. It never contains the token.
    pub fn validate(&self) -> anyhow::Result<()> {
        self.validate_token()?;
        self.validate_addressing()?;
        ensure!(
            self.timeout_secs > 0,
            "`timeout_secs` must be greater than 0"
        );
        Ok(())
    }

    fn validate_token(&self) -> anyhow::Result<()> {
        let Some(token) = &self.token else {
            anyhow::bail!("`token` must be set");
        };
        ensure!(
            !token.expose_secret().trim().is_empty(),
            "`token` is empty (is the variable it expands from empty?)"
        );
        Ok(())
    }

    fn validate_addressing(&self) -> anyhow::Result<()> {
        let address = self.address.as_str();
        ensure!(!address.trim().is_empty(), "`address` must not be empty");
        ensure!(
            !address.chars().any(char::is_whitespace),
            "`address` must not contain whitespace"
        );
        ensure!(
            address.starts_with("http://") || address.starts_with("https://"),
            "`address` must start with http:// or https://"
        );
        let https = address.starts_with("https://");
        let uri: http::Uri = address
            .parse()
            .map_err(|_| anyhow::anyhow!("`address` is not a valid URL"))?;
        ensure!(uri.host().is_some(), "`address` must contain a host");
        ensure!(
            !uri.authority().is_some_and(|a| a.as_str().contains('@')),
            "`address` must not carry user info; the plugin authenticates with the Vault token"
        );
        ensure!(
            https || is_loopback_address(address),
            "`address`: http:// is allowed only for a loopback address; use https://"
        );
        if let Some(tls) = &self.tls {
            ensure!(https, "`tls` requires an https:// `address`");
            tls.validate()?;
        }
        validate_path("mount", &self.mount)?;
        validate_path("path_prefix", &self.path_prefix)?;
        if let Some(ns) = &self.namespace {
            ensure!(
                !ns.trim().is_empty(),
                "`namespace` must not be blank when set"
            );
        }
        Ok(())
    }
}

impl VaultTlsConfig {
    fn validate(&self) -> anyhow::Result<()> {
        for (key, path) in [
            ("tls.ca_file", &self.ca_file),
            ("tls.client_cert_file", &self.client_cert_file),
            ("tls.client_key_file", &self.client_key_file),
        ] {
            if let Some(path) = path {
                ensure!(!path.trim().is_empty(), "`{key}` is empty");
            }
        }
        ensure!(
            self.client_cert_file.is_some() == self.client_key_file.is_some(),
            "`tls.client_cert_file` and `tls.client_key_file` must be set together"
        );
        Ok(())
    }
}

/// A KV v2 mount or prefix: non-empty segments joined by single slashes.
fn validate_path(key: &str, value: &str) -> anyhow::Result<()> {
    ensure!(!value.is_empty(), "`{key}` must not be empty");
    ensure!(
        !value.starts_with('/') && !value.ends_with('/'),
        "`{key}` must not start or end with a slash"
    );
    ensure!(
        value.split('/').all(|segment| !segment.is_empty()),
        "`{key}` must not contain an empty path segment"
    );
    ensure!(
        !value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '?' || c == '#'),
        "`{key}` must not contain whitespace, `?` or `#`"
    );
    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "config_tests.rs"]
mod config_tests;
