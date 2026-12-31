//! Explicit rustls integration boundary for TLS bootstrap and configuration.
//!
//! Protocol code needs rustls types. Application primitives use the facade's
//! hash, MAC, RNG and signature APIs instead of backend-specific factories.
//!
//! Also home of the TLS bundles of ADR-0013
//! (`cpt-cf-adr-encryption-between-processes`): [`TlsBundle`] loads and
//! validates a named set of PEM files and reloads them when they change, and
//! [`is_local_endpoint`] decides which endpoints may stay plaintext when TLS is
//! required between processes. [`ServerTls`] serves a listener from a
//! bundle, with the `client_auth` of its [`ListenerTlsConfig`].
//! [`secure_profile_listener_violation`] is the listener rule of the secure
//! installation profile.

mod bundle;
mod endpoint;
mod pem;
mod profile;
mod server;
mod x509;

pub use bundle::{
    BetweenProcesses, DEFAULT_RELOAD_INTERVAL, ReloadOutcome, TlsBundle, TlsBundleError,
    TlsBundleSpec, TlsFingerprints, TlsMaterial, TlsMinVersion,
};
pub use endpoint::{
    UNPARSABLE_ENDPOINT, is_local_endpoint, is_loopback_ip_literal, is_unix_socket_endpoint,
    redact_endpoint,
};
pub use pem::pem_error_text;
pub use profile::secure_profile_listener_violation;
pub use rustls::crypto::CryptoProvider;
pub use server::{ClientAuth, ListenerTlsConfig, PeerCertificates, ServerTls, ServerTlsError};

/// Construct the provider selected by this build's platform/FIPS policy.
///
/// This neither installs a process-wide provider nor claims deployment
/// validation. TLS bootstrap retains its conflict checks and runtime witness;
/// application primitives validate their independently cached provider.
#[must_use]
pub fn configured_provider() -> CryptoProvider {
    crate::provider::configured_provider()
}

/// The provider TLS bundles and configs of this process are built with: the
/// installed process default (bootstrap installs [`configured_provider`]).
///
/// Without an installed provider a `fips` build refuses, as `toolkit-http`
/// does for its clients; any other build uses [`configured_provider`] itself,
/// without installing it.
///
/// # Errors
/// [`NoCryptoProvider`] in a `fips` build with no installed provider.
pub fn tls_provider() -> Result<std::sync::Arc<CryptoProvider>, NoCryptoProvider> {
    if let Some(installed) = CryptoProvider::get_default() {
        return Ok(std::sync::Arc::clone(installed));
    }
    if cfg!(feature = "fips") {
        return Err(NoCryptoProvider);
    }
    Ok(std::sync::Arc::new(configured_provider()))
}

/// A `fips` build was asked for TLS before the process had an installed rustls
/// crypto provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "no rustls CryptoProvider is installed; under --features fips call \
     toolkit::bootstrap::init_crypto_provider() before building any TLS bundle or config"
)]
pub struct NoCryptoProvider;
