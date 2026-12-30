// Created: 2026-10-04 by Constructor Tech
// Updated: 2026-10-06 by Constructor Tech
//! Direct construction of the plugin client, without the gear or the `ClientHub`.
//!
//! The gear's `init` and [`client_from_config`] go through the same
//! [`build_service`], so a client built by hand behaves exactly like the one
//! the gear registers: the same validation, the same HTTP transport. Neither talks to Vault while building.

use std::sync::Arc;

use credstore_sdk::CredStorePluginClientV2;

use crate::config::VaultCredStorePluginConfig;
use crate::domain::Service;
use crate::infra::http::HttpTransport;

/// Validates `cfg` and builds the service over the `toolkit-http` transport.
///
/// # Errors
/// The configuration is invalid (see
/// [`VaultCredStorePluginConfig::validate`]), the token is missing or
/// malformed, or the HTTP client cannot be built.
///
/// # Panics
/// Call it inside a Tokio runtime: the HTTP client starts a background task
/// for its request buffer, and building it outside a runtime panics.
pub fn build_service(cfg: &VaultCredStorePluginConfig) -> anyhow::Result<Arc<Service>> {
    cfg.validate()?;
    let transport = HttpTransport::from_config(cfg)?;
    Ok(Arc::new(Service::new(Arc::new(transport), cfg)))
}

/// Builds the Vault / `OpenBao` plugin client directly from its configuration,
/// for a binary that runs outside the gear (for example a value-migration tool
/// that writes into this plugin) and so has no `ClientHub` to resolve it from.
///
/// The configuration is checked exactly as the gear checks it at startup
/// ([`VaultCredStorePluginConfig::validate`]), and the client is the very one
/// the gear registers. Nothing else happens: no request is sent to Vault, no
/// instance is published to the types-registry, no gear is started. Use the
/// same `address`, `mount`, `path_prefix`, `namespace` and token as the running
/// gear, or the versions this client writes are not the ones the gear reads.
///
/// The configuration is used as given: `${VAR}` placeholders are **not**
/// expanded here (the gear expands them while it loads its `config` block), so
/// expand them first or build the struct in code.
///
/// # Errors
/// An error naming the offending key when the configuration is invalid, or
/// when the token is empty or malformed. It never contains the token.
///
/// # Panics
/// Call it inside a Tokio runtime: the HTTP client starts a background task
/// for its request buffer, and building it outside a runtime panics.
pub fn client_from_config(
    cfg: &VaultCredStorePluginConfig,
) -> anyhow::Result<Arc<dyn CredStorePluginClientV2>> {
    Ok(build_service(cfg)?)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "factory_tests.rs"]
mod factory_tests;
