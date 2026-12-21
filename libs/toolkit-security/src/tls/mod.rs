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
pub use endpoint::{is_local_endpoint, is_loopback_ip_literal};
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

/// The provider TLS configs of this process are built with: the installed
/// process default when there is one (bootstrap installs
/// [`configured_provider`]), otherwise [`configured_provider`] itself.
#[must_use]
pub fn tls_provider() -> std::sync::Arc<CryptoProvider> {
    CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| std::sync::Arc::new(configured_provider()))
}
