//! The private CA and the `localhost` certificate it signs.

use std::sync::{Arc, Once};

use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::TlsAcceptor;

/// A private CA made for one `IdP` and the `localhost` leaf it signed.
///
/// The keys live in memory only; the CA certificate is the one thing a test
/// writes to disk, through [`crate::TestIdp::write_ca_bundle`].
pub struct Pki {
    ca_pem: String,
    leaf: CertificateDer<'static>,
    leaf_key: PrivateKeyDer<'static>,
}

impl std::fmt::Debug for Pki {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pki").finish_non_exhaustive()
    }
}

impl Pki {
    /// Make a fresh CA key and certificate, and a `localhost` leaf it signs.
    ///
    /// # Panics
    ///
    /// Panics if rcgen cannot generate a key or sign a certificate.
    #[must_use]
    pub fn generate() -> Self {
        let mut ca_params = CertificateParams::new(Vec::<String>::new())
            .unwrap_or_else(|error| panic!("CA parameters: {error}"));
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "expense-reports test-idp CA");
        let ca_key = KeyPair::generate().unwrap_or_else(|error| panic!("CA key: {error}"));
        let ca = CertifiedIssuer::self_signed(ca_params, ca_key)
            .unwrap_or_else(|error| panic!("CA certificate: {error}"));

        let leaf_key = KeyPair::generate().unwrap_or_else(|error| panic!("leaf key: {error}"));
        let leaf = CertificateParams::new(vec!["localhost".to_owned()])
            .unwrap_or_else(|error| panic!("leaf parameters: {error}"))
            .signed_by(&leaf_key, &ca)
            .unwrap_or_else(|error| panic!("leaf certificate: {error}"));

        Self {
            ca_pem: ca.pem(),
            leaf: leaf.der().clone(),
            leaf_key: PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
        }
    }

    /// The CA certificate in PEM form.
    #[must_use]
    pub fn ca_pem(&self) -> &str {
        &self.ca_pem
    }

    /// A TLS acceptor that presents the `localhost` leaf.
    ///
    /// # Panics
    ///
    /// Panics if rustls refuses the leaf certificate or its key.
    #[must_use]
    pub fn acceptor(&self) -> TlsAcceptor {
        Self::install_crypto_provider();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            toolkit_security::tls::configured_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap_or_else(|error| panic!("server TLS versions: {error}"))
        .with_no_client_auth()
        .with_single_cert(vec![self.leaf.clone()], self.leaf_key.clone_key())
        .unwrap_or_else(|error| panic!("server TLS config: {error}"));
        TlsAcceptor::from(Arc::new(config))
    }

    /// Install the workspace's rustls crypto provider once per process; a
    /// provider some other code installed first is kept.
    fn install_crypto_provider() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            drop(toolkit_security::tls::configured_provider().install_default());
        });
    }
}
